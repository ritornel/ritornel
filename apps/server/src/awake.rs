//! When a hub keeps its machine from sleeping. A sleeping hub is one its
//! satellites cannot reach, but a satellite or a player stays linked for
//! good, so being linked is not reason enough. A setting chooses,
//! [`Awake`]: while a linked server is active or an external player plays,
//! the default; always; or never. [`keeps_awake`] is the rule, and the one place it is written.
//! See "Keeping a hub awake" in docs/internals/server.md.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use ritornel_contract::{Awake, Id};
use tracing::{info, warn};

/// How long a linked server's word that it plays holds without another. A
/// satellite says so every ten seconds, so this is three missed.
const PLAYING_HOLDS: Duration = Duration::from_secs(30);

/// How often the hub asks whether it may let its machine sleep again.
pub(crate) const CHECK_EVERY: Duration = Duration::from_secs(60);

/// How long the hub waits to ask the system again after it refused.
const ASK_AGAIN: Duration = Duration::from_secs(60);

/// The rule: whether the machine is kept awake at `now`, as `setting`
/// says, given what the linked servers have done.
pub(crate) fn keeps_awake(setting: Awake, activity: &Activity, now: Instant) -> bool {
    match setting {
        Awake::WhileActive { minutes } => {
            activity.plays(now)
                || activity.called_within(Duration::from_secs(u64::from(minutes) * 60), now)
        }
        Awake::Always => true,
        Awake::Never => false,
    }
}

/// Whether a linked server's call to `method` is activity. Saying hello,
/// subscribing to events, pinging and polling the player list are how a
/// link keeps itself and its picker up to date, so they keep nothing awake.
pub(crate) fn is_activity(method: &str) -> bool {
    !matches!(
        method,
        "server.hello"
            | "events.subscribe"
            | "events.unsubscribe"
            | "link.ping"
            | "link.event"
            | "link.renew"
            | "link.confirm"
            | "players.list"
    )
}

/// What a hub knows of its linked servers' activity.
#[derive(Debug, Default)]
pub(crate) struct Activity {
    /// Each linked server's last call that is activity.
    called: HashMap<Id, Instant>,
    /// Until when each linked server that said it plays is taken to play.
    playing: HashMap<Id, Instant>,
    /// The external players of this hub that play: it sends them audio.
    sounding: HashSet<Id>,
}

impl Activity {
    /// The linked server `server` made a call at `now`.
    pub(crate) fn called(&mut self, server: Id, now: Instant) {
        self.called.insert(server, now);
    }

    /// The linked server `server` said at `now` whether it plays.
    pub(crate) fn pinged(&mut self, server: Id, playing: bool, now: Instant) {
        if playing {
            self.playing.insert(server, now + PLAYING_HOLDS);
        } else {
            self.playing.remove(&server);
        }
    }

    /// The external player `player` began to play at `now`, or ceased to.
    /// One that is paused fetches the rest of its track from this hub if it
    /// is played on at the device, so the hub stays for a while after.
    #[cfg(any(feature = "upnp", test))]
    pub(crate) fn sounds(&mut self, player: Id, sounds: bool, now: Instant) {
        if sounds {
            self.sounding.insert(player);
        } else {
            self.sounding.remove(&player);
            self.called(player, now);
        }
    }

    /// `server` is no longer linked.
    pub(crate) fn forget(&mut self, server: Id) {
        self.called.remove(&server);
        self.playing.remove(&server);
    }

    fn plays(&self, now: Instant) -> bool {
        !self.sounding.is_empty() || self.playing.values().any(|until| now < *until)
    }

    fn called_within(&self, window: Duration, now: Instant) -> bool {
        self.called
            .values()
            .any(|at| now.duration_since(*at) < window)
    }
}

/// A hub's wake setting, its linked servers' activity, and what keeps the
/// machine awake while the rule says so.
#[derive(Debug, Default)]
pub(crate) struct KeptAwake {
    pub(crate) setting: Awake,
    /// Whether `setting` is one a call stored, and not the default.
    pub(crate) set_by_call: bool,
    pub(crate) activity: Activity,
    held: Option<crate::platform::Awake>,
    /// Whether this run asks the system at all (`Run::keep_awake`).
    pub(crate) asks: bool,
    /// When the system last refused to keep the machine awake.
    refused_at: Option<Instant>,
}

impl KeptAwake {
    /// Whether the machine is kept awake now.
    pub(crate) fn held(&self) -> bool {
        self.held.is_some()
    }

    /// Holds the machine awake, or lets it go, as the rule says at
    /// `now`, and says whether it is held.
    pub(crate) fn follow_the_rule(&mut self, now: Instant) -> bool {
        // A helper the system refused has ended, and holds nothing.
        if let Some(held) = &mut self.held
            && !held.holds()
        {
            self.held = None;
            self.refused_at = Some(now);
            warn!(
                "the system did not keep this machine from sleeping: keep it awake by its own \
                 settings"
            );
        }
        let wanted = keeps_awake(self.setting, &self.activity, now);
        let may_ask = self
            .refused_at
            .is_none_or(|at| now.duration_since(at) >= ASK_AGAIN);
        if wanted && self.held.is_none() && may_ask && self.asks {
            match crate::platform::stay_awake(
                "Ritornel keeps this hub awake for its linked servers and players",
            ) {
                Ok(held) => {
                    info!(setting = ?self.setting, "the system is asked to keep this machine from sleeping");
                    self.held = Some(held);
                }
                Err(error) => {
                    self.refused_at = Some(now);
                    warn!(
                        %error,
                        "this machine may sleep: keep it awake by its own settings"
                    );
                }
            }
        } else if !wanted && let Some(held) = self.held.take() {
            drop(held);
            info!(setting = ?self.setting, "the machine may sleep");
        }
        self.held.is_some()
    }
}

/// Lets a hub's machine sleep again once no linked server is active, and
/// finishes what could not be revoked before, for as long as the server runs.
pub(crate) async fn check(core: std::sync::Arc<crate::dispatch::Core>) {
    let mut stop = core.shutdown_signal();
    while crate::dispatch::wait_or_stop(&mut stop, CHECK_EVERY).await {
        let _ = core
            .run_in_flight(|core| {
                core.check_awake();
                core.finish_revocations();
            })
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);
    const MS: Duration = Duration::from_millis(1);
    const WHILE_ACTIVE: Awake = Awake::WhileActive { minutes: 30 };

    fn server(n: u8) -> Id {
        Id::from_bytes([n; 16])
    }

    #[tokio::test(start_paused = true)]
    async fn periodic_awake_check_runs_off_the_async_worker() {
        use std::sync::Arc;
        use std::task::Poll;
        use std::thread::{ThreadId, current};

        #[derive(Debug)]
        struct ObservedClock(tokio::sync::watch::Sender<ThreadId>);

        impl ritornel_engine::Clock for ObservedClock {
            fn now_ms(&self) -> i64 {
                0
            }

            fn instant(&self) -> Instant {
                self.0.send_replace(current().id());
                Instant::now()
            }
        }

        let worker = current().id();
        let clock = Arc::new(ObservedClock(tokio::sync::watch::Sender::new(worker)));
        let (core, _scratch) = crate::testing::core_with_clock(Default::default(), clock.clone());
        // Subscribe after startup so the next clock read belongs to check_awake.
        let mut reads = clock.0.subscribe();
        let mut check = Box::pin(check(Arc::clone(&core)));
        // Arm the periodic timer before advancing it, then wait for the worker in real time.
        let first_poll = std::future::poll_fn(|cx| Poll::Ready(check.as_mut().poll(cx))).await;
        assert!(first_poll.is_pending());
        tokio::time::advance(CHECK_EVERY + Duration::from_millis(1)).await;
        tokio::time::resume();
        let task = tokio::spawn(check);
        tokio::time::timeout(Duration::from_secs(60), reads.changed())
            .await
            .expect("periodic wake check never read the clock")
            .unwrap();
        core.begin_shutdown();
        task.await.unwrap();
        assert_ne!(*reads.borrow(), worker);
    }

    #[test]
    fn keeping_the_link_is_not_activity() {
        for kept in [
            "server.hello",
            "events.subscribe",
            "events.unsubscribe",
            "link.ping",
            "link.event",
            "link.renew",
            "link.confirm",
            "players.list",
        ] {
            assert!(!is_activity(kept), "{kept}");
        }
        for used in [
            "artists.list",
            "link.copies",
            "link.observation",
            "servers.list",
        ] {
            assert!(is_activity(used), "{used}");
        }
    }

    #[test]
    fn the_default_is_while_active_for_thirty_minutes() {
        assert_eq!(Awake::default(), WHILE_ACTIVE);
    }

    #[test]
    fn a_server_unlinked_keeps_nothing_awake() {
        let start = Instant::now();
        let mut activity = Activity::default();
        activity.called(server(1), start);
        activity.pinged(server(1), true, start);
        activity.forget(server(1));
        assert!(!keeps_awake(WHILE_ACTIVE, &activity, start));
    }

    #[test]
    fn a_call_keeps_the_hub_awake_for_the_window_and_no_longer() {
        let start = Instant::now();
        let mut activity = Activity::default();
        assert!(
            !keeps_awake(WHILE_ACTIVE, &activity, start),
            "linked alone is not active"
        );
        activity.called(server(1), start);
        assert!(keeps_awake(
            WHILE_ACTIVE,
            &activity,
            start + 30 * MINUTE - MS
        ));
        assert!(!keeps_awake(WHILE_ACTIVE, &activity, start + 30 * MINUTE));
        activity.called(server(2), start + 20 * MINUTE);
        assert!(keeps_awake(WHILE_ACTIVE, &activity, start + 30 * MINUTE));
        let five = Awake::WhileActive { minutes: 5 };
        assert!(!keeps_awake(five, &activity, start + 25 * MINUTE));
    }

    #[test]
    fn a_server_that_plays_keeps_the_hub_awake_while_it_says_so() {
        let only_playing = Awake::WhileActive { minutes: 0 };
        let start = Instant::now();
        let mut activity = Activity::default();
        activity.pinged(server(1), true, start);
        assert!(keeps_awake(
            only_playing,
            &activity,
            start + PLAYING_HOLDS - MS
        ));
        activity.pinged(server(1), true, start + PLAYING_HOLDS - MS);
        assert!(keeps_awake(
            only_playing,
            &activity,
            start + 2 * PLAYING_HOLDS - 2 * MS
        ));
        // A server that stops saying so stops keeping it, and one that
        // says it has stopped does at once.
        assert!(!keeps_awake(
            only_playing,
            &activity,
            start + 2 * PLAYING_HOLDS
        ));
        let mut activity = Activity::default();
        activity.pinged(server(2), true, start);
        activity.pinged(server(2), false, start + MS);
        assert!(!keeps_awake(only_playing, &activity, start + 2 * MS));
    }

    #[test]
    fn an_external_player_keeps_the_hub_awake_while_it_plays_and_a_while_after() {
        let only_playing = Awake::WhileActive { minutes: 0 };
        let start = Instant::now();
        let mut activity = Activity::default();
        activity.sounds(server(1), true, start);
        activity.sounds(server(2), true, start);
        assert!(keeps_awake(only_playing, &activity, start + 600 * MINUTE));
        assert!(!keeps_awake(Awake::Never, &activity, start));
        activity.sounds(server(1), false, start + 600 * MINUTE);
        assert!(keeps_awake(only_playing, &activity, start + 600 * MINUTE));
        activity.sounds(server(2), false, start + 600 * MINUTE);
        assert!(!keeps_awake(only_playing, &activity, start + 600 * MINUTE));
        assert!(keeps_awake(
            WHILE_ACTIVE,
            &activity,
            start + 630 * MINUTE - MS
        ));
        assert!(!keeps_awake(WHILE_ACTIVE, &activity, start + 630 * MINUTE));
    }

    #[test]
    fn a_run_that_does_not_ask_holds_nothing() {
        let mut kept = KeptAwake {
            setting: Awake::Always,
            ..KeptAwake::default()
        };
        assert!(!kept.asks);
        assert!(!kept.follow_the_rule(Instant::now()));
        assert!(!kept.held());
    }

    #[test]
    fn always_and_never_do_not_ask_what_linked_servers_do() {
        let start = Instant::now();
        let mut activity = Activity::default();
        assert!(keeps_awake(Awake::Always, &activity, start));
        activity.pinged(server(1), true, start);
        activity.called(server(1), start);
        assert!(!keeps_awake(Awake::Never, &activity, start + MS));
    }
}
