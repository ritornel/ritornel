//! Last.fm in the server: the client and its API key and secret, the
//! sign-ins in progress, the job that syncs an account's history, when the
//! hub starts that job by itself, and the worker that scrobbles and tells
//! Last.fm what is playing. See "Last.fm" in docs/internals/history.md.
//!
//! All of it is built with the `lastfm` feature. Without it a server has
//! the same calls, which say Last.fm is not built in, and links nothing of
//! `ritornel-lastfm` or `scrobl`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(feature = "lastfm")]
use std::time::Duration;

use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::dispatch::Core;

/// The service's name, in `server.db` and the library.
#[cfg(feature = "lastfm")]
pub(crate) const SERVICE: &str = "lastfm";

/// The kind of the job that syncs an account's history.
pub(crate) const SYNC_JOB: &str = "lastfm.sync";

/// The longest the scrobbler sleeps with nothing to do. It is also how
/// late the six-hourly import may start.
#[cfg(feature = "lastfm")]
const IDLE: Duration = Duration::from_secs(60);

/// How long after an import ends a client opening starts another.
#[cfg(feature = "lastfm")]
pub(crate) const IMPORT_ON_OPEN_AFTER: Duration = Duration::from_secs(60 * 60);

/// How long after an import ends the hub starts another by itself.
#[cfg(feature = "lastfm")]
pub(crate) const IMPORT_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

/// How this run reaches Last.fm. Everything but the credentials is for
/// tests alone.
#[derive(Debug, Clone, Default)]
pub struct LastfmRun {
    /// The API key and secret from the environment. With none, the server
    /// looks in its data directory.
    #[cfg(feature = "lastfm")]
    pub credentials: Option<ritornel_lastfm::ApiCredentials>,
    /// For tests: a loopback address to send everything to, with no pause
    /// between requests.
    #[cfg(any(test, feature = "test-hooks"))]
    pub base_url: Option<String>,
    /// For tests: a span holds at most this many scrobbles.
    #[cfg(any(test, feature = "test-hooks"))]
    pub chunk: Option<u64>,
    /// For tests: rows to a page.
    #[cfg(any(test, feature = "test-hooks"))]
    pub page_size: Option<u32>,
    /// For the crash test: the server aborts straight after the library
    /// commits this many batches of a sync.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fail_after_batch: Option<u64>,
}

/// What every session shares of Last.fm.
#[derive(Debug)]
pub(crate) struct Lastfm {
    #[cfg(all(feature = "lastfm", any(test, feature = "test-hooks")))]
    fail_after_batch: Option<u64>,
    /// What wakes the scrobbler task.
    wake: Notify,
    /// Set when a client opens, until the scrobbler task has looked at
    /// whether that starts an import.
    opened: AtomicBool,
    /// The client, when the server has an API key and secret.
    #[cfg(feature = "lastfm")]
    client: Option<ritornel_lastfm::Lastfm>,
    /// Why there is no client, when the credentials could not be read.
    #[cfg(feature = "lastfm")]
    problem: Option<String>,
    /// Sign-ins in progress or finished, by the ID handed out for each.
    #[cfg(feature = "lastfm")]
    sign_ins: std::sync::Mutex<std::collections::HashMap<ritornel_contract::Id, SignInSlot>>,
    /// Monotonic sequence assigned to each started sign-in so finishing an
    /// older attempt clears only older abandoned entries and preserves newer
    /// sign-ins started while it was waiting on Last.fm.
    #[cfg(feature = "lastfm")]
    next_sign_in_seq: std::sync::atomic::AtomicU64,
    /// One pending track per player, in the order their starts were reported.
    #[cfg(feature = "lastfm")]
    playing: Slots,
    /// Per-account pause, session turn lock, and unsettled batch buffer shared
    /// between the scrobbler and session mutations.
    #[cfg(feature = "lastfm")]
    state: ScrobbleState,
}

/// A sign-in slot in [`Lastfm::sign_ins`]: pending entries serialize concurrent
/// finishes via their mutex, while completed entries stay lock-free so cleanup
/// never drops them.
#[cfg(feature = "lastfm")]
#[derive(Debug, Clone)]
enum SignInSlot {
    Pending {
        seq: u64,
        entry: Arc<tokio::sync::Mutex<PendingSignIn>>,
    },
    Done(String),
}

/// Where an unfinished sign-in has got to.
#[cfg(feature = "lastfm")]
#[derive(Debug, Clone)]
enum PendingSignIn {
    /// Waiting for the listener to approve the token.
    Waiting(ritornel_lastfm::AuthToken),
    /// Approved by Last.fm (which consumes the one-shot token), waiting to be
    /// saved in the stores. Kept in memory across a failed write so retrying
    /// `lastfm.signInFinish` does not re-exchange a spent token.
    Approved(ritornel_lastfm::Account),
}

impl Lastfm {
    /// Builds what this run needs. A server with no API key and secret has
    /// no client, and says so when asked; a credentials file others may
    /// read is refused, and said so in the log.
    #[cfg_attr(not(feature = "lastfm"), allow(unused_variables))]
    pub(crate) fn new(run: LastfmRun, data_dir: &std::path::Path) -> Self {
        #[cfg(feature = "lastfm")]
        {
            use tracing::{debug, info, warn};
            let found = match run.credentials {
                Some(credentials) => Ok(Some(credentials)),
                None => ritornel_lastfm::ApiCredentials::find(|_| None, data_dir),
            };
            let settings = ritornel_lastfm::Settings::default();
            #[cfg(any(test, feature = "test-hooks"))]
            let settings = ritornel_lastfm::Settings {
                min_interval: if run.base_url.is_some() {
                    Duration::ZERO
                } else {
                    settings.min_interval
                },
                base_url: run.base_url,
                chunk: run.chunk.unwrap_or(settings.chunk),
                page_size: run.page_size.unwrap_or(settings.page_size),
                ..settings
            };
            let (client, problem) = match found {
                Ok(Some(credentials)) => {
                    match ritornel_lastfm::Lastfm::new(credentials, settings) {
                        Ok(client) => {
                            info!("Last.fm: an API key and secret are set");
                            (Some(client), None)
                        }
                        Err(error) => {
                            warn!(%error, "Last.fm's client could not be built");
                            (None, Some(error.to_string()))
                        }
                    }
                }
                Ok(None) => {
                    debug!(
                        "Last.fm: no API key and secret; set {} and {}, or put them in {}",
                        ritornel_lastfm::KEY_VARIABLE,
                        ritornel_lastfm::SECRET_VARIABLE,
                        ritornel_lastfm::CREDENTIALS_FILE
                    );
                    (None, None)
                }
                Err(problem) => {
                    warn!(%problem, "Last.fm's API key and secret could not be read");
                    (None, Some(problem))
                }
            };
            Self {
                #[cfg(any(test, feature = "test-hooks"))]
                fail_after_batch: run.fail_after_batch,
                wake: Notify::new(),
                opened: AtomicBool::new(false),
                client,
                problem,
                sign_ins: std::sync::Mutex::default(),
                next_sign_in_seq: std::sync::atomic::AtomicU64::new(0),
                playing: Slots::default(),
                state: ScrobbleState::default(),
            }
        }
        #[cfg(not(feature = "lastfm"))]
        Self {
            wake: Notify::new(),
            opened: AtomicBool::new(false),
        }
    }

    /// Wakes the scrobbler.
    pub(crate) fn wake(&self) {
        self.wake.notify_one();
    }

    /// Says a client such as the desktop app has opened, which may start
    /// an import. The scrobbler decides, so that a hello never waits on it.
    pub(crate) fn client_opened(&self) {
        self.opened.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }

    /// The newest start replaces only this player's pending send.
    #[cfg(feature = "lastfm")]
    pub(crate) fn began(
        &self,
        player: ritornel_contract::Id,
        appearance: ritornel_contract::Id,
        duration_ms: u64,
    ) {
        self.playing.put(Began {
            player,
            appearance,
            duration_ms,
            at: std::time::Instant::now(),
        });
        self.wake.notify_one();
    }

    /// Records the displayed track for comparison after the library resolves redirects.
    #[cfg(feature = "lastfm")]
    pub(crate) fn still_playing(
        &self,
        player: ritornel_contract::Id,
        appearance: ritornel_contract::Id,
    ) {
        self.playing.report(player, appearance);
    }

    /// A presence connection ended or was replaced.
    #[cfg(feature = "lastfm")]
    pub(crate) fn cancel_now_playing(&self, player: ritornel_contract::Id) {
        self.playing.cancel(player);
    }

    /// Drops every start made under the old account or scrobbling setting.
    #[cfg(feature = "lastfm")]
    pub(crate) fn forget_now_playing(&self) {
        self.playing.clear_all();
    }

    /// Clears any in-memory refused session key after a new sign-in or
    /// sign-out commits under the session turn.
    #[cfg(feature = "lastfm")]
    pub(crate) fn clear_refused(&self) {
        self.state.clear_refused();
    }

    /// For tests: answers to a batch that could not be recorded.
    #[cfg(all(test, feature = "lastfm"))]
    pub(crate) async fn leave_unsettled(&self, settled: Vec<(i64, ritornel_engine::Settled)>) {
        *self.state.unsettled.lock().await = settled;
    }

    /// For tests: how many answers wait to be recorded.
    #[cfg(all(test, feature = "lastfm"))]
    pub(crate) async fn unsettled_count(&self) -> usize {
        self.state.unsettled.lock().await.len()
    }

    /// For tests: shared scrobble coordination state.
    #[cfg(all(test, feature = "lastfm"))]
    pub(crate) fn state(&self) -> &ScrobbleState {
        &self.state
    }
}

#[cfg(feature = "lastfm")]
pub(crate) use enabled::*;

#[cfg(feature = "lastfm")]
mod enabled {
    use std::collections::VecDeque;
    use std::future::Future;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use ritornel_contract::methods::{LastfmSignInFinish, Method};
    use ritornel_contract::{ErrorCode, ErrorReason, Id, RpcError, SyncSummary};
    use ritornel_engine::{
        Due, Job, JobCancel, JobState, JobStop, LibraryStore, Observations, Progress, ServerStore,
        ServiceKey, ServiceSession, Settled,
    };
    use ritornel_lastfm::{
        DAILY_LIMIT, NotShown, Outcome, Playing, Sent, SessionKey, ToScrobble, Unsent,
    };
    use ritornel_source::{
        Batch, Error as SourceError, HistorySource, Love, LovesStored, Progress as Read, Sink,
        Span, Stored,
    };
    use serde::{Deserialize, Serialize};
    use tracing::{debug, error, info, warn};

    use std::sync::atomic::{AtomicBool, Ordering};

    use super::{IMPORT_EVERY, IMPORT_ON_OPEN_AFTER, Lastfm, PendingSignIn, SERVICE, SignInSlot};
    use crate::dispatch::{Core, lock};

    /// What may start an import on its own.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Trigger {
        /// The hub has just started.
        Start,
        /// A client such as the desktop app has opened.
        ClientOpened,
        /// The scrobbler's thread woke, as it does at least every minute.
        Timer,
    }

    impl Trigger {
        fn as_str(self) -> &'static str {
            match self {
                Self::Start => "start",
                Self::ClientOpened => "client_opened",
                Self::Timer => "timer",
            }
        }
    }

    /// What a look at whether an import is due came to.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) enum Auto {
        /// A sync was queued: this job.
        Started(Id),
        /// One is queued or running already, and that one counts.
        Running,
        /// The last one ended too recently.
        NotDue,
        /// None starts on its own, and this is why.
        Off(String),
        /// One was due and could not be queued.
        Failed(String),
    }

    pub(crate) fn ms(duration: std::time::Duration) -> i64 {
        i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
    }

    /// Whether `trigger` starts an import, given when the last one ended.
    /// A failed one counts, so a failure waits for the next trigger.
    pub(crate) fn due(trigger: Trigger, last_ended_ms: Option<i64>, now_ms: i64) -> bool {
        let after = match trigger {
            Trigger::Start => return true,
            Trigger::ClientOpened => IMPORT_ON_OPEN_AFTER,
            Trigger::Timer => IMPORT_EVERY,
        };
        last_ended_ms.is_none_or(|ended| !(0..ms(after)).contains(&now_ms.saturating_sub(ended)))
    }

    /// One look at whether an import is due, as the scrobbler's thread
    /// takes it each time it wakes. Its first look is the hub's start.
    pub(crate) fn import_tick(core: &Core, lastfm: &Lastfm, first: bool) -> Auto {
        let opened = lastfm.opened.swap(false, Ordering::SeqCst);
        let trigger = if first {
            Trigger::Start
        } else if opened {
            Trigger::ClientOpened
        } else {
            Trigger::Timer
        };
        let auto = core.import_if_due(trigger);
        let (timer, trigger) = (trigger == Trigger::Timer, trigger.as_str());
        match &auto {
            Auto::Started(job_id) => {
                info!(trigger, job_id = %job_id, "a Last.fm import starts on its own")
            }
            Auto::Running => debug!(trigger, "a Last.fm import is already queued or running"),
            // The timer would say so every minute.
            Auto::NotDue | Auto::Off(_) if timer => {}
            Auto::NotDue => debug!(trigger, "the last Last.fm import ended too recently"),
            Auto::Off(why) => debug!(trigger, why = %why, "no Last.fm import starts on its own"),
            Auto::Failed(failure) => {
                warn!(trigger, error = %failure, "a Last.fm import could not be started")
            }
        }
        auto
    }

    /// How long a play that could not be sent waits before it is sent
    /// again.
    const RETRY_MS: i64 = 5 * 60 * 1000;
    const _: () = assert!(RETRY_MS <= ritornel_engine::LONGEST_RETRY_MS);

    /// How long plays that met the account's daily limit wait before they
    /// are sent again, the longest a play waits. Last.fm does not say when
    /// the limit lifts.
    pub(super) const DAILY_LIMIT_RETRY_MS: i64 = ritornel_engine::LONGEST_RETRY_MS;

    /// How long the account sends nothing after the daily limit is met.
    pub(super) const DAILY_LIMIT_WAIT: std::time::Duration =
        std::time::Duration::from_secs(60 * 60);

    /// How long the account sends nothing after Last.fm refuses a request
    /// whole: long enough not to throw every queued play at a refusal,
    /// short enough that a request refused for its own content does not
    /// hold back the rest for long.
    pub(super) const REFUSED_WAIT: std::time::Duration = std::time::Duration::from_secs(5 * 60);

    /// How long the account sends nothing after a batch went unanswered:
    /// the plays in it may have arrived and wait for an import to say, so
    /// the rest wait rather than meet the same fate while Last.fm, or the
    /// way to it, is failing.
    pub(super) const UNANSWERED_WAIT: std::time::Duration = std::time::Duration::from_secs(5 * 60);

    /// How long a track is heard before Last.fm is told it is playing:
    /// skipping through several tells it of the one stopped at alone.
    const SETTLE: std::time::Duration = std::time::Duration::from_secs(1);

    /// The longest a track waits to be shown as playing. One older, kept
    /// back while the scrobbler was busy, is let go.
    const STALE: std::time::Duration = std::time::Duration::from_secs(10);

    /// A track that began to be heard.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct Began {
        pub(crate) player: Id,
        pub(crate) appearance: Id,
        pub(crate) duration_ms: u64,
        pub(crate) at: Instant,
    }

    /// What there is to show as playing.
    #[derive(Debug, PartialEq, Eq)]
    pub(crate) enum Taken {
        /// Nothing.
        Nothing,
        /// A track that has not settled yet: look again after this long.
        Wait(std::time::Duration),
        /// This track.
        Show(Arc<Began>),
    }

    #[derive(Debug)]
    struct Pending {
        began: Arc<Began>,
        // A playing snapshot can name the canonical appearance instead of the queue entry's ID.
        displayed: Option<Id>,
    }

    /// Starts in arrival order. A repeat replaces even an identical track on the same player.
    #[derive(Debug, Default)]
    pub(crate) struct Slots(std::sync::Mutex<VecDeque<Pending>>);

    impl Slots {
        pub(crate) fn put(&self, began: Began) {
            let mut slots = lock(&self.0);
            slots.retain(|pending| pending.began.player != began.player);
            slots.push_back(Pending {
                began: Arc::new(began),
                displayed: None,
            });
        }

        pub(super) fn report(&self, player: Id, appearance: Id) {
            if let Some(pending) = lock(&self.0).iter_mut().find(|p| p.began.player == player) {
                pending.displayed = Some(appearance);
            }
        }

        pub(super) fn cancel(&self, player: Id) {
            lock(&self.0).retain(|pending| pending.began.player != player);
        }

        pub(super) fn clear_all(&self) {
            lock(&self.0).clear();
        }

        fn next(&self, now: Instant) -> Taken {
            let mut slots = lock(&self.0);
            while let Some(first) = slots.front() {
                let age = now.saturating_duration_since(first.began.at);
                if age < SETTLE {
                    return Taken::Wait(SETTLE - age);
                }
                if age <= STALE {
                    return Taken::Show(Arc::clone(&first.began));
                }
                slots.pop_front();
            }
            Taken::Nothing
        }

        // Keep the item cancellable while looking up its session and track.
        fn finish(&self, began: &Arc<Began>, canonical: Option<Id>) -> bool {
            lock(&self.0)
                .pop_front_if(|first| Arc::ptr_eq(&first.began, began))
                .is_some_and(|pending| {
                    pending
                        .displayed
                        .is_none_or(|id| id == began.appearance || Some(id) == canonical)
                })
        }
    }

    /// Whose turn it is with the session: the scrobbler's, from its read of
    /// the session until what it sent as that session is recorded, or a
    /// change's. A change waits for a batch on its way, and the scrobbler
    /// stops once a change is waiting, so no batch leaves as a session
    /// that has changed since, and a change is never kept waiting long.
    ///
    /// Both the scrobbler and session-mutating RPCs acquire this turn
    /// asynchronously before dispatching their short store work onto Tokio's
    /// blocking pool, so waiting on the turn never occupies a blocking thread
    /// or holds the stores lock.
    #[derive(Debug, Default)]
    pub(crate) struct Turn {
        lock: tokio::sync::Mutex<()>,
        changes: std::sync::atomic::AtomicUsize,
    }

    #[derive(Debug)]
    struct ChangeCount<'a>(&'a std::sync::atomic::AtomicUsize);

    impl Drop for ChangeCount<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// A change to the session under way: while it is held, nothing is
    /// sent.
    #[derive(Debug)]
    pub(crate) struct Change<'a> {
        _held: tokio::sync::MutexGuard<'a, ()>,
        _count: ChangeCount<'a>,
    }

    impl Turn {
        /// Waits asynchronously for a batch on its way to be recorded, and
        /// holds the scrobbler back until the change is dropped.
        pub(crate) async fn change(&self) -> Change<'_> {
            self.changes.fetch_add(1, Ordering::SeqCst);
            let _count = ChangeCount(&self.changes);
            Change {
                _held: self.lock.lock().await,
                _count,
            }
        }

        /// The scrobbler's turn for one batch, unless a change is waiting
        /// or under way.
        async fn batch(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
            if self.changing() {
                return None;
            }
            let held = self.lock.lock().await;
            // A change may have begun to wait meanwhile.
            (!self.changing()).then_some(held)
        }

        pub(crate) fn changing(&self) -> bool {
            self.changes.load(Ordering::SeqCst) > 0
        }
    }

    /// In-memory coordination shared between the scrobbler and session changes.
    #[derive(Debug, Default)]
    pub(crate) struct ScrobbleState {
        pub(crate) turn: Turn,
        /// Per-account monotonic deadlines until which nothing is scrobbled,
        /// because Last.fm said the daily limit was reached, refused a
        /// request, or left a batch unanswered.
        paused: std::sync::Mutex<std::collections::HashMap<Id, tokio::time::Instant>>,
        /// Session key that Last.fm refused when persisting `sign_in_again`
        /// failed: kept suppressed and retried until recorded or replaced.
        refused: std::sync::Mutex<Option<SessionKey>>,
        /// What became of the last batch sent, when it could not be recorded:
        /// recorded before anything more is sent.
        pub(super) unsettled: tokio::sync::Mutex<Vec<(i64, Settled)>>,
    }

    impl ScrobbleState {
        fn note_refused(&self, key: SessionKey) {
            *lock(&self.refused) = Some(key);
        }

        pub(super) fn clear_refused(&self) {
            *lock(&self.refused) = None;
        }

        fn clear_refused_if(&self, key: &SessionKey) {
            let mut refused = lock(&self.refused);
            if refused.as_ref().is_some_and(|k| k.expose() == key.expose()) {
                *refused = None;
            }
        }

        fn has_pending_refused(&self) -> bool {
            lock(&self.refused).is_some()
        }

        fn pending_refused(&self) -> Option<SessionKey> {
            lock(&self.refused).clone()
        }

        fn is_refused(&self, key: &str) -> bool {
            lock(&self.refused)
                .as_ref()
                .is_some_and(|refused| refused.expose() == key)
        }

        fn is_paused(&self, account: Id) -> bool {
            let now = tokio::time::Instant::now();
            let mut paused = lock(&self.paused);
            paused.retain(|_, until| now < *until);
            paused.contains_key(&account)
        }

        fn pause(&self, account: Id, wait: Duration) {
            let now = tokio::time::Instant::now();
            let mut paused = lock(&self.paused);
            paused.retain(|_, until| now < *until);
            paused.insert(account, now + wait);
        }

        #[cfg(test)]
        fn paused_remaining(&self, account: Id) -> Option<Duration> {
            let now = tokio::time::Instant::now();
            let mut paused = lock(&self.paused);
            paused.retain(|_, until| now < *until);
            paused
                .get(&account)
                .and_then(|until| until.checked_duration_since(now))
        }
    }

    /// Durable session and delivery persistence for the Last.fm scrobbler.
    pub(crate) trait ScrobbleStore: Send + Sync {
        /// This server's session at Last.fm, as it is now.
        fn session(&self) -> impl Future<Output = Option<ServiceSession>> + Send;

        /// Whether nothing is sent for `account` until an import has run (as in
        /// a restored library). Fails closed (`true`) on store errors.
        fn held_for_import(&self, account: Id) -> impl Future<Output = bool> + Send;

        /// Records eligible plays to scrobble for `account` since `from_ms`.
        /// Returns `false` if planning failed.
        fn plan_deliveries(&self, account: Id, from_ms: i64) -> impl Future<Output = bool> + Send;

        /// Takes up to `limit` due plays for `account`, checked against `from_ms`.
        fn take_due(
            &self,
            account: Id,
            from_ms: i64,
            limit: usize,
        ) -> impl Future<Output = Option<Vec<Due>>> + Send;

        /// Records what became of a batch of sent plays. Returns `false` if it
        /// could not be written.
        fn settle(&self, settled: Vec<(i64, Settled)>) -> impl Future<Output = bool> + Send;

        /// Records that Last.fm refused `key`. Returns `false` if the refusal
        /// could not be persisted.
        fn refuse_session(&self, key: &SessionKey) -> impl Future<Output = bool> + Send;

        /// Resolves the canonical appearance ID and track names for Now Playing.
        fn playing(&self, appearance: Id) -> impl Future<Output = Option<(Id, Playing)>> + Send;

        /// The time now, in Unix milliseconds.
        fn now_ms(&self) -> i64;
    }

    /// Outward Last.fm transport used by the scrobbler.
    pub(crate) trait ScrobbleClient: Send + Sync {
        /// Sends up to `MAX_BATCH` plays as `key`, once.
        fn scrobble(
            &self,
            key: &SessionKey,
            plays: &[ToScrobble],
        ) -> impl Future<Output = Result<Sent, Unsent>> + Send;

        /// Tells Last.fm what is playing now as `key`, once.
        fn now_playing(
            &self,
            key: &SessionKey,
            playing: &Playing,
        ) -> impl Future<Output = Result<(), NotShown>> + Send;
    }

    impl ScrobbleClient for ritornel_lastfm::Lastfm {
        async fn scrobble(&self, key: &SessionKey, plays: &[ToScrobble]) -> Result<Sent, Unsent> {
            Self::scrobble(self, key, plays).await
        }

        async fn now_playing(&self, key: &SessionKey, playing: &Playing) -> Result<(), NotShown> {
            Self::now_playing(self, key, playing).await
        }
    }

    /// Server-backed [`ScrobbleStore`] that offloads every SQLite read/write
    /// onto Tokio's blocking pool so async workers never stall on DB locks.
    #[derive(Debug, Clone)]
    pub(crate) struct CoreScrobbleStore(pub(crate) Arc<Core>);

    impl CoreScrobbleStore {
        async fn blocking<T: Send + 'static>(
            &self,
            work: impl FnOnce(&Core) -> T + Send + 'static,
        ) -> Option<T> {
            let core = Arc::clone(&self.0);
            match tokio::task::spawn_blocking(move || work(&core)).await {
                Ok(value) => Some(value),
                // Fail safe for outbound sends: returning `None` never sends
                // what it could not confirm taking, and keeps any unsettled
                // answers for retry.
                Err(error) if error.is_panic() => {
                    error!(%error, "a Last.fm store task panicked");
                    None
                }
                Err(_) => None,
            }
        }

        async fn library<T: Send + 'static>(
            &self,
            work: impl FnOnce(&LibraryStore) -> Result<T, ritornel_engine::Error> + Send + 'static,
        ) -> Option<Result<T, ritornel_engine::Error>> {
            self.blocking(move |core| core.with_library(|_, lib| work(lib)))
                .await
                .flatten()
        }
    }

    impl ScrobbleStore for CoreScrobbleStore {
        async fn session(&self) -> Option<ServiceSession> {
            self.blocking(|core| core.with_stores(|s| s.server().service_session(SERVICE)))
                .await
                .flatten()
                .and_then(Result::ok)
                .flatten()
        }

        async fn held_for_import(&self, account: Id) -> bool {
            match self
                .library(move |lib| lib.history().held_for_import(account))
                .await
            {
                Some(Ok(held)) => held.is_some(),
                Some(Err(error)) => {
                    error!(%error, "whether scrobbling waits for an import could not be read");
                    true
                }
                None => true,
            }
        }

        async fn plan_deliveries(&self, account: Id, from_ms: i64) -> bool {
            match self
                .library(move |lib| lib.history().plan_deliveries(account, from_ms))
                .await
            {
                Some(Ok(0)) => true,
                Some(Ok(planned)) => {
                    info!(planned, "plays to scrobble are recorded");
                    true
                }
                Some(Err(error @ ritornel_engine::Error::HistoryRebuilding)) => {
                    debug!(%error, "plays to scrobble wait for the rebuild");
                    false
                }
                Some(Err(error)) => {
                    error!(%error, "plays to scrobble could not be recorded");
                    false
                }
                None => false,
            }
        }

        async fn take_due(&self, account: Id, from_ms: i64, limit: usize) -> Option<Vec<Due>> {
            match self
                .library(move |lib| lib.history().take_due_deliveries(account, from_ms, limit))
                .await
            {
                Some(Ok(due)) => Some(due),
                Some(Err(error @ ritornel_engine::Error::HistoryRebuilding)) => {
                    debug!(%error, "plays to scrobble wait for the rebuild");
                    None
                }
                Some(Err(error)) => {
                    error!(%error, "plays to scrobble could not be taken");
                    None
                }
                None => None,
            }
        }

        async fn settle(&self, settled: Vec<(i64, Settled)>) -> bool {
            match self
                .library(move |lib| lib.history().settle_deliveries(settled))
                .await
            {
                Some(Ok(())) => true,
                Some(Err(error)) => {
                    error!(%error, "what became of scrobbles could not be recorded");
                    false
                }
                None => false,
            }
        }

        async fn refuse_session(&self, key: &SessionKey) -> bool {
            let key = key.clone();
            self.blocking(move |core| {
                match core.with_stores(|s| s.server().refuse_service_session(SERVICE, key.expose()))
                {
                    Some(Ok(())) => true,
                    Some(Err(error)) => {
                        error!(%error, "a refused session could not be recorded");
                        false
                    }
                    None => false,
                }
            })
            .await
            .unwrap_or(false)
        }

        async fn playing(&self, appearance: Id) -> Option<(Id, Playing)> {
            let names = match self
                .library(move |lib| lib.history().playing(appearance))
                .await
            {
                Some(Ok(Some(names))) => names,
                // Not the library's hub, which alone scrobbles.
                None => return None,
                Some(Ok(None)) => {
                    debug!("the track playing has no artist or title to show at Last.fm");
                    return None;
                }
                Some(Err(error)) => {
                    warn!(%error, "the track playing could not be read for Last.fm");
                    return None;
                }
            };
            Some((
                names.appearance,
                Playing {
                    artist: names.artist,
                    title: names.title,
                    album: names.album,
                    album_artist: names.album_artist,
                    track_number: names.track_number.and_then(|n| u32::try_from(n).ok()),
                    duration_ms: None,
                },
            ))
        }

        fn now_ms(&self) -> i64 {
            self.0.now_ms()
        }
    }

    enum ShowOutcome {
        Shown,
        Refused,
        Failed(String),
    }

    async fn flush_refused(
        _turn: &tokio::sync::MutexGuard<'_, ()>,
        state: &ScrobbleState,
        store: &impl ScrobbleStore,
    ) {
        let Some(key) = state.pending_refused() else {
            return;
        };
        if store.refuse_session(&key).await {
            state.clear_refused_if(&key);
        }
    }

    async fn refuse_key(
        _turn: &tokio::sync::MutexGuard<'_, ()>,
        state: &ScrobbleState,
        store: &impl ScrobbleStore,
        key: SessionKey,
    ) {
        if !store.refuse_session(&key).await {
            state.note_refused(key);
        }
    }

    /// Sends each settled start in arrival order. Returns the time until the
    /// next start settles, or until a busy account can be checked again.
    pub(crate) async fn show_settled(
        lastfm: &Lastfm,
        store: &impl ScrobbleStore,
        client: Option<&impl ScrobbleClient>,
        now: impl Fn() -> Instant,
        stop: &AtomicBool,
    ) -> Option<Duration> {
        while !stop.load(Ordering::SeqCst) {
            let began = match lastfm.playing.next(now()) {
                Taken::Nothing => return None,
                Taken::Wait(wait) => return Some(wait),
                Taken::Show(began) => began,
            };
            // A real change clears the old starts. A replay may leave them pending.
            let Some(turn) = lastfm.state.turn.batch().await else {
                return Some(SETTLE);
            };
            let outgoing = match client {
                Some(client) => playing_for(&turn, &lastfm.state, store, &began)
                    .await
                    .map(|(appearance, session, playing)| (appearance, client, session, playing)),
                None => None,
            };
            let canonical = outgoing.as_ref().map(|(id, ..)| *id);
            let outcome = if lastfm.playing.finish(&began, canonical)
                && !stop.load(Ordering::SeqCst)
                && now().saturating_duration_since(began.at) <= STALE
                && let Some((_, client, session, playing)) = outgoing
            {
                Some(show(&turn, &lastfm.state, store, client, &session, &playing).await)
            } else {
                None
            };
            drop(turn);
            match outcome {
                Some(ShowOutcome::Shown) => debug!("Last.fm is told what is playing"),
                Some(ShowOutcome::Refused) => {
                    warn!("Last.fm refused the session: nothing is scrobbled until a new sign-in");
                }
                Some(ShowOutcome::Failed(detail)) => {
                    debug!(error = %detail, "Last.fm could not be told what is playing");
                }
                None => {}
            }
        }
        None
    }

    async fn playing_for(
        turn: &tokio::sync::MutexGuard<'_, ()>,
        state: &ScrobbleState,
        store: &impl ScrobbleStore,
        began: &Began,
    ) -> Option<(Id, ServiceSession, Playing)> {
        flush_refused(turn, state, store).await;
        let session = store.session().await?;
        if session.scrobble_from_ms.is_none()
            || session.sign_in_again
            || state.is_refused(session.key.expose())
        {
            return None;
        }
        if store.held_for_import(session.account).await {
            return None;
        }
        let (appearance, mut playing) = store.playing(began.appearance).await?;
        playing.duration_ms = i64::try_from(began.duration_ms).ok().filter(|ms| *ms > 0);
        Some((appearance, session, playing))
    }

    async fn show(
        turn: &tokio::sync::MutexGuard<'_, ()>,
        state: &ScrobbleState,
        store: &impl ScrobbleStore,
        client: &impl ScrobbleClient,
        session: &ServiceSession,
        playing: &Playing,
    ) -> ShowOutcome {
        let key = SessionKey::new(session.key.expose());
        match client.now_playing(&key, playing).await {
            Ok(()) => ShowOutcome::Shown,
            Err(NotShown::SignInAgain(_)) => {
                refuse_key(turn, state, store, key).await;
                ShowOutcome::Refused
            }
            Err(NotShown::Failed(detail)) => ShowOutcome::Failed(detail),
        }
    }

    /// How often a sync's counters are saved and sent to subscribers.
    const SAVE_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

    fn unavailable(message: &str) -> RpcError {
        RpcError::new(ErrorCode::Unavailable, message)
    }

    impl Lastfm {
        /// Waits asynchronously for a batch the scrobbler is sending to be
        /// recorded, and holds it back while the session changes: signed out
        /// or with scrobbling off, the change is the cutoff, and nothing more
        /// goes out as the session before it.
        pub(crate) async fn hold(&self) -> Change<'_> {
            self.state.turn.change().await
        }

        /// Whether the server has an API key and secret.
        pub(crate) fn configured(&self) -> bool {
            self.client.is_some()
        }

        /// The client, or why there is none.
        pub(crate) fn client(&self) -> Result<&ritornel_lastfm::Lastfm, RpcError> {
            self.client.as_ref().ok_or_else(|| {
                let reason = self.problem.clone().unwrap_or_else(|| {
                    format!(
                        "this server has no Last.fm API key and secret: set {} and {} in its \
                         environment, or put them in {} in its data directory, readable by \
                         you alone, and start it again",
                        ritornel_lastfm::KEY_VARIABLE,
                        ritornel_lastfm::SECRET_VARIABLE,
                        ritornel_lastfm::CREDENTIALS_FILE
                    )
                });
                unavailable(&reason).with_reason(ErrorReason::NoCredentials)
            })
        }

        /// Starts a sign-in: a token from Last.fm, kept here under a new
        /// ID, and the address where the listener approves it.
        pub(crate) async fn begin_sign_in(&self, id: Id) -> Result<String, RpcError> {
            let started = self
                .client()?
                .begin_sign_in()
                .await
                .map_err(|error| unavailable(&error.to_string()))?;
            let mut map = lock(&self.sign_ins);
            let seq = self.next_sign_in_seq.fetch_add(1, Ordering::SeqCst);
            map.insert(
                id,
                SignInSlot::Pending {
                    seq,
                    entry: Arc::new(tokio::sync::Mutex::new(PendingSignIn::Waiting(
                        started.token,
                    ))),
                },
            );
            Ok(started.approval_url)
        }

        /// Finishes a sign-in: serializes concurrent finish calls for `id`,
        /// exchanges the token with Last.fm without holding local store locks,
        /// retains the approved account across persistence errors so retrying
        /// never re-exchanges Last.fm's one-shot token, and persists it under
        /// the session turn only if this sign-in has not been invalidated by a
        /// concurrent sign-out or newer finished sign-in.
        pub(crate) async fn finish_sign_in<F, Fut>(
            &self,
            id: Id,
            keep: F,
        ) -> Result<Option<String>, RpcError>
        where
            F: FnOnce(ritornel_lastfm::Account) -> Fut,
            Fut: Future<Output = Result<(), RpcError>>,
        {
            let not_found = || {
                RpcError::new(
                    ErrorCode::NotFound,
                    "no such sign-in on this server: start another",
                )
            };
            let (seq, entry) = match lock(&self.sign_ins).get(&id).cloned() {
                Some(SignInSlot::Done(account)) => return Ok(Some(account)),
                Some(SignInSlot::Pending { seq, entry }) => (seq, entry),
                None => return Err(not_found()),
            };
            let mut state = entry.lock().await;
            // Re-check after acquiring the per-sign-in lock in case another
            // finish completed or a sign-out invalidated this slot meanwhile.
            match lock(&self.sign_ins).get(&id) {
                Some(SignInSlot::Done(account)) => return Ok(Some(account.clone())),
                Some(SignInSlot::Pending { entry: current, .. })
                    if Arc::ptr_eq(current, &entry) => {}
                _ => return Err(not_found()),
            }
            let account = match &*state {
                PendingSignIn::Approved(account) => account.clone(),
                PendingSignIn::Waiting(token) => {
                    let token = token.clone();
                    let Some(account) = self
                        .client()?
                        .finish_sign_in(&token)
                        .await
                        .map_err(|error| unavailable(&error.to_string()))?
                    else {
                        return Ok(None);
                    };
                    *state = PendingSignIn::Approved(account.clone());
                    account
                }
            };
            let change = self.hold().await;
            // Re-validate under the session turn so an in-flight HTTP reply
            // cannot undo a sign-out or overwrite a newer sign-in that
            // committed while this call waited.
            let still_current = matches!(
                lock(&self.sign_ins).get(&id),
                Some(SignInSlot::Pending { entry: current, .. }) if Arc::ptr_eq(current, &entry)
            );
            if !still_current {
                return Err(not_found());
            }
            let name = account.name.clone();
            keep(account).await?;
            self.forget_now_playing();
            self.clear_refused();
            {
                let mut map = lock(&self.sign_ins);
                map.insert(id, SignInSlot::Done(name.clone()));
                // Drop older abandoned pending sign-ins, but preserve any newer
                // pending sign-in that started while this finish waited on HTTP.
                map.retain(|_, slot| match slot {
                    SignInSlot::Done(_) => true,
                    SignInSlot::Pending { seq: other, .. } => *other > seq,
                });
            }
            drop(change);
            drop(state);
            info!(account = %name, "signed in to Last.fm");
            Ok(Some(name))
        }

        /// Removes unfinished (`Pending`) sign-in entries while leaving
        /// completed (`Done`) entries intact for replay. Callers hold the
        /// session turn so in-flight finishes re-check under the same turn
        /// before persisting.
        pub(crate) fn clear_pending_sign_ins(&self) {
            lock(&self.sign_ins).retain(|_, slot| matches!(slot, SignInSlot::Done(_)));
        }
    }

    /// The params of a sync's job, as kept in the job's row. They are read
    /// back by later servers, so unlike the call's params they ignore what
    /// they do not know.
    #[derive(Debug, Clone, Copy, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub(crate) struct SyncJobParams {
        /// The `lastfm.sync` command that queued the job.
        pub(crate) command_id: ritornel_contract::CommandId,
        /// Whether the sync reads the whole history again.
        #[serde(default)]
        pub(crate) full: bool,
        /// Who asked. No one, for a sync the hub started by itself.
        #[serde(flatten)]
        pub(crate) asked_by: crate::jobs::AskedBy,
    }

    /// Where a sync writes: the library, through the one ingest call, with
    /// the job's counters saved as it goes.
    struct JobSink<'a> {
        core: &'a Core,
        #[cfg(any(test, feature = "test-hooks"))]
        fail_after_batch: Option<u64>,
        account: Id,
        job: &'a Job,
        /// Whether the sync reads everything again, which sets aside what
        /// an earlier one stored twice.
        full: bool,
        /// Who asked for the sync, which its writes are attributed to.
        client: Option<ritornel_engine::Client>,
        cancel: JobCancel,
        /// Set when a guarded library write stopped before beginning its
        /// transaction so `run_sync` distinguishes cancellation or shutdown
        /// from a real database failure.
        stopped: Option<JobStop>,
        batches: u64,
        /// The stretch of the history read so far, which is read oldest
        /// first and up to when the sync began.
        read: Option<Span>,
        summary: SyncSummary,
        saved: Instant,
    }

    fn sink_failed(error: impl std::fmt::Display) -> SourceError {
        SourceError::sink(error.to_string())
    }

    impl JobSink<'_> {
        fn library<T>(
            &mut self,
            work: impl FnOnce(&LibraryStore) -> Result<T, ritornel_engine::Error>,
        ) -> Result<T, SourceError> {
            match self.core.with_library(|_, library| work(library)) {
                Some(Ok(value)) => Ok(value),
                Some(Err(ritornel_engine::Error::JobStopped(stop))) => {
                    self.stopped = Some(stop);
                    Err(sink_failed("stopped"))
                }
                Some(Err(error)) => Err(sink_failed(error)),
                None => Err(sink_failed("the library is closed")),
            }
        }

        fn save(&mut self, read: &Read) {
            let progress = Progress {
                step: i64::try_from(self.batches).unwrap_or(i64::MAX),
                checkpoint_json: serde_json::to_string(&self.summary).ok(),
                done: i64::try_from(read.read).unwrap_or(i64::MAX),
                total: read.total.and_then(|total| i64::try_from(total).ok()),
                label: read.label.clone(),
                ..Progress::default()
            };
            let row = self.job.id;
            if let Some(Ok(job)) = self
                .core
                .with_stores(|stores| stores.server().save_progress(row, progress))
            {
                self.core.publish_job(&job);
            }
            self.saved = Instant::now();
        }
    }

    impl Sink for JobSink<'_> {
        fn cursor(&mut self) -> Result<Option<String>, SourceError> {
            let account = self.account;
            self.library(|library| library.history().history_cursor(account))
        }

        fn commit(&mut self, batch: Batch) -> Result<Stored, SourceError> {
            let (account, full, cancel) = (self.account, self.full, self.cancel.clone());
            let client = self.client;
            let outcome = self.library(|library| {
                library.history().ingest_guarded(
                    Observations::Imports {
                        account,
                        batch: &batch,
                        full,
                    },
                    client,
                    cancel,
                )
            })?;
            let ritornel_engine::IngestOutcome::Imports(stored) = outcome else {
                return Err(sink_failed("imports ingested as a listen"));
            };
            self.batches += 1;
            self.read = Some(Span {
                from_ms: self.read.map_or(batch.span.from_ms, |read| read.from_ms),
                to_ms: batch.span.to_ms,
            });
            self.summary.read += batch.records.len() as u64;
            self.summary.new += stored.new;
            self.summary.gone += stored.gone;
            if stored.set_aside > 0 {
                info!(
                    set_aside = stored.set_aside,
                    "a full sync set aside scrobbles an earlier import stored twice"
                );
            }
            #[cfg(any(test, feature = "test-hooks"))]
            if self.fail_after_batch == Some(self.batches) {
                // The crash test asked for the server to die here, after
                // the library committed the batch and its cursor.
                crate::fail_point();
            }
            Ok(stored)
        }

        fn loves(&mut self, loves: Vec<Love>) -> Result<LovesStored, SourceError> {
            let (account, client, cancel) = (self.account, self.client, self.cancel.clone());
            let stored = self.library(|library| {
                library
                    .history()
                    .replace_loves_guarded(account, &loves, client, cancel)
            })?;
            self.summary.loved = Some(stored.loved);
            Ok(stored)
        }

        fn progress(&mut self, progress: Read) {
            if self.saved.elapsed() >= SAVE_EVERY || progress.read == 0 {
                self.save(&progress);
            }
        }

        fn stopping(&self) -> bool {
            self.cancel.stopped().is_some()
        }
    }

    /// Runs a claimed sync to its end, or until the server stops, which
    /// leaves it claimed for the next run to carry on from the cursor.
    ///
    /// Performs synchronous SQLite I/O through `JobSink` and post-sync
    /// matching, so production callers must drive it from a dedicated blocking
    /// thread (such as `ritornel-jobs` via `Handle::block_on`) and never spawn
    /// it onto a shared Tokio async worker. Isolated unit tests may drive it
    /// directly on a `#[tokio::test]` runtime when nothing else contends for
    /// that worker.
    pub(crate) async fn run_sync(
        core: &Core,
        mut job: Job,
        shutdown: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        info!(job_id = %job.public_id, kind = %job.kind, "a job is claimed");
        loop {
            let (row, job_id) = (job.id, job.public_id);
            let finish = |state: JobState,
                          failure: Option<String>,
                          summary: Option<&SyncSummary>| {
                let finished = core.with_stores(|stores| {
                    if let Some(summary) = summary {
                        stores.server().save_progress(row, summed(summary))?;
                    }
                    stores.server().finish_job(row, state, failure)
                });
                match finished {
                    Some(Ok(job)) => {
                        match &job.error {
                            Some(failure) if job.state == JobState::Failed => warn!(
                                job_id = %job_id,
                                error = %failure,
                                "a Last.fm sync failed: the next import tries again"
                            ),
                            _ => info!(
                                job_id = %job_id,
                                state = job.state.as_str(),
                                "a job ended"
                            ),
                        }
                        core.publish_job(&job);
                    }
                    Some(Err(failed)) => {
                        error!(job_id = %job_id, error = %failed, "a job's end could not be saved")
                    }
                    None => {}
                }
            };
            let cancel = match crate::jobs::cancel_handle(core, row, shutdown) {
                Some(Ok(cancel)) => cancel,
                Some(Err(failed)) => {
                    return finish(JobState::Failed, Some(failed.to_string()), None);
                }
                None => return,
            };
            match cancel.stopped() {
                Some(JobStop::Cancelled) => return finish(JobState::Canceled, None, None),
                Some(JobStop::Shutdown) => return,
                None => {}
            }
            let Some(lastfm) = core.lastfm() else {
                return finish(
                    JobState::Failed,
                    Some("Last.fm is not set up".to_owned()),
                    None,
                );
            };
            let client = match lastfm.client() {
                Ok(client) => client,
                Err(error) => return finish(JobState::Failed, Some(error.message), None),
            };
            let asked = serde_json::from_str::<SyncJobParams>(&job.params_json).ok();
            let full = asked.is_some_and(|asked| asked.full);
            let session = core.with_stores(|stores| stores.server().service_session(SERVICE));
            let session = match session {
                Some(Ok(Some(session))) => session,
                Some(Ok(None)) => {
                    return finish(
                        JobState::Failed,
                        Some("not signed in to Last.fm".to_owned()),
                        None,
                    );
                }
                Some(Err(failed)) => {
                    return finish(JobState::Failed, Some(failed.to_string()), None);
                }
                None => return,
            };
            // Asked for one account, while another is signed in now: it would
            // read the other's history and say it was this one's.
            if job.target != Some(session.account) {
                warn!(job_id = %job_id, "a Last.fm sync for an account no longer signed in is cancelled");
                return finish(
                    JobState::Canceled,
                    Some(format!(
                        "another account, {}, was signed in after this import was asked for",
                        session.account_name
                    )),
                    None,
                );
            }
            let mut sink = JobSink {
                core,
                #[cfg(any(test, feature = "test-hooks"))]
                fail_after_batch: lastfm.fail_after_batch,
                account: session.account,
                job: &job,
                full,
                client: asked.and_then(|asked| asked.asked_by.client()),
                cancel: cancel.clone(),
                stopped: None,
                batches: 0,
                read: None,
                summary: SyncSummary::default(),
                saved: Instant::now(),
            };
            let synced = client
                .source(&session.account_name)
                .sync(&mut sink, full)
                .await;
            let stopped = sink.stopped;
            let read = sink.read;
            let mut summary = sink.summary;
            match synced {
                Ok(synced) if synced.stopped => {
                    if cancel.stopped() == Some(JobStop::Cancelled) {
                        finish(JobState::Canceled, None, Some(&summary));
                    }
                    // Stopped with the server: the next run carries on.
                    return;
                }
                Ok(synced) => {
                    summary.source_total = synced.source_total;
                    let account = session.account;
                    let after = core.with_library(|_, library| {
                        let matched = library
                            .history()
                            .match_library_for_guarded(account, cancel.clone())?;
                        Ok::<_, ritornel_engine::Error>((
                            matched,
                            library.history().imported_count(account)?,
                        ))
                    });
                    match after {
                        Some(Err(ritornel_engine::Error::JobStopped(JobStop::Cancelled))) => {
                            return finish(JobState::Canceled, None, Some(&summary));
                        }
                        Some(Err(ritornel_engine::Error::JobStopped(JobStop::Shutdown))) => return,
                        Some(Ok((matched, stored))) => {
                            // What Last.fm has is known now: plays a restored
                            // library had waiting that it took are not sent.
                            // A listing cut short may have left out the very
                            // scrobble a held play is, so the hold stays.
                            let mut wake = false;
                            let released = if let Some(read) = read.filter(|_| synced.as_counted) {
                                core.with_library(|_, library| {
                                    library.history().release_hold_guarded(
                                        account,
                                        read,
                                        cancel.clone(),
                                    )
                                })
                            } else {
                                let held = core.with_library(|_, library| {
                                    library.history().held_for_import(account)
                                });
                                if let Some(Ok(Some(_))) = held {
                                    warn!(
                                        "Last.fm's listing did not match its scrobble count: \
                                         scrobbling stays held until an import matches it"
                                    );
                                }
                                None
                            };
                            match released {
                                Some(Err(ritornel_engine::Error::JobStopped(
                                    JobStop::Cancelled,
                                ))) => {
                                    return finish(JobState::Canceled, None, Some(&summary));
                                }
                                Some(Err(ritornel_engine::Error::JobStopped(
                                    JobStop::Shutdown,
                                ))) => {
                                    return;
                                }
                                Some(Ok(true)) => {
                                    info!(
                                        "an import has run since the restore: scrobbling resumes"
                                    );
                                    wake = true;
                                }
                                Some(Err(failed)) => {
                                    error!(error = %failed, "scrobbling could not be resumed after an import")
                                }
                                Some(Ok(false)) | None => {}
                            }
                            let shown = shows(read, synced.as_counted, &summary);
                            match recheck_unknown(core, account, shown, &cancel) {
                                Some(Err(ritornel_engine::Error::JobStopped(
                                    JobStop::Cancelled,
                                ))) => {
                                    return finish(JobState::Canceled, None, Some(&summary));
                                }
                                Some(Err(ritornel_engine::Error::JobStopped(
                                    JobStop::Shutdown,
                                ))) => {
                                    return;
                                }
                                Some(Ok(again)) if again > 0 => {
                                    info!(
                                        again,
                                        "scrobbles never answered are not at Last.fm, and are sent again"
                                    );
                                    wake = true;
                                }
                                Some(Err(failed)) => {
                                    error!(
                                        error = %failed,
                                        "scrobbles never answered could not be checked after an import"
                                    )
                                }
                                Some(Ok(_)) | None => {}
                            }
                            // Once what is to be sent is settled, and not before.
                            if wake {
                                core.wake_scrobbler();
                            }
                            summary.matched_after = matched as u64;
                            summary.stored = u64::try_from(stored).ok();
                            info!(
                                read = summary.read,
                                new = summary.new,
                                gone = summary.gone,
                                stored = stored,
                                lastfm_total = ?summary.source_total,
                                as_counted = synced.as_counted,
                                "the Last.fm history is synced"
                            );
                            // A full sync asked for while this one ran: the job
                            // reads the whole history again rather than end.
                            let ended = core.with_stores(|stores| {
                                stores.server().save_progress(row, summed(&summary))?;
                                stores.server().finish_succeeded_job(row, &job.params_json)
                            });
                            match ended {
                                Some(Ok(Ok(job))) => {
                                    info!(job_id = %job_id, state = job.state.as_str(), "a job ended");
                                    core.publish_job(&job);
                                    return;
                                }
                                Some(Ok(Err(upgraded))) => {
                                    info!(
                                        job_id = %job_id,
                                        "a full sync was asked for while this one ran: it reads \
                                         the whole history now"
                                    );
                                    job.params_json = upgraded;
                                }
                                Some(Err(failed)) => {
                                    error!(job_id = %job_id, error = %failed, "a job's end could not be saved");
                                    return;
                                }
                                None => return,
                            }
                        }
                        Some(Err(failed)) => {
                            return finish(
                                JobState::Failed,
                                Some(failed.to_string()),
                                Some(&summary),
                            );
                        }
                        None => return,
                    }
                }
                Err(failed) => match stopped.or_else(|| cancel.stopped()) {
                    Some(JobStop::Cancelled) => {
                        return finish(JobState::Canceled, None, Some(&summary));
                    }
                    Some(JobStop::Shutdown) => return,
                    None => {
                        return finish(JobState::Failed, Some(failed.to_string()), Some(&summary));
                    }
                },
            }
        }
    }

    /// What a sync's read can show is missing at Last.fm: nothing when it
    /// listed no scrobble at all, not as many as Last.fm counted, or not every
    /// one held from that stretch. A list cut short looks the same as one a
    /// scrobble never reached.
    fn shows(read: Option<Span>, as_counted: bool, summary: &SyncSummary) -> Option<Span> {
        read.filter(|_| as_counted && summary.read > 0 && summary.gone == 0)
    }

    /// Records what a sync's read shows of the account's scrobbles that were
    /// never answered, while the account is signed in. Returns how many are
    /// to be sent again.
    fn recheck_unknown(
        core: &Core,
        account: Id,
        read: Option<Span>,
        cancel: &JobCancel,
    ) -> Option<Result<usize, ritornel_engine::Error>> {
        let session = match core.with_stores(|stores| stores.server().service_session(SERVICE))? {
            Ok(session) => session,
            Err(failed) => return Some(Err(failed)),
        };
        let from_ms = session
            .filter(|session| session.account == account && !session.sign_in_again)
            .and_then(|session| session.scrobble_from_ms);
        core.with_library(|_, library| {
            library.history().recheck_unknown_deliveries(
                account,
                read,
                from_ms,
                Some(cancel.clone()),
            )
        })
    }

    /// A sync's counters, as its job's progress keeps them.
    fn summed(summary: &SyncSummary) -> Progress {
        Progress {
            checkpoint_json: serde_json::to_string(summary).ok(),
            done: i64::try_from(summary.read).unwrap_or(i64::MAX),
            total: summary.source_total.and_then(|t| i64::try_from(t).ok()),
            ..Progress::default()
        }
    }

    fn to_send(due: &Due) -> ToScrobble {
        ToScrobble {
            artist: due.artist.clone(),
            title: due.title.clone(),
            album: due.album.clone(),
            album_artist: due.album_artist.clone(),
            track_number: due.track_number.and_then(|n| u32::try_from(n).ok()),
            duration_ms: due.duration_ms,
            timestamp_s: u64::try_from(due.timestamp_s).unwrap_or(0),
        }
    }

    /// Records what is eligible to be scrobbled and sends what is due, in
    /// batches, until nothing is due. Each batch is marked as being sent
    /// before it leaves.
    pub(crate) async fn scrobble_once(
        lastfm: &Lastfm,
        store: &impl ScrobbleStore,
        stop: &AtomicBool,
    ) {
        // What was sent is recorded first, whatever has become of the
        // session since: signed out, refused or with scrobbling off, the
        // answers it had are still the plays' own.
        let Some(recovered) = record_unsettled(&lastfm.state.unsettled, store).await else {
            return;
        };
        log_settled_earlier(recovered);
        // Persist any unrecorded refusal under the session turn so a delayed
        // write cannot race with a same-key re-authentication.
        if lastfm.state.has_pending_refused()
            && let Some(turn) = lastfm.state.turn.batch().await
        {
            flush_refused(&turn, &lastfm.state, store).await;
        }
        let Ok(client) = lastfm.client() else {
            return;
        };
        let Some(session) = store.session().await else {
            return;
        };
        let Some(from) = session
            .scrobble_from_ms
            .filter(|_| !session.sign_in_again && !lastfm.state.is_refused(session.key.expose()))
        else {
            return;
        };
        if !store.plan_deliveries(session.account, from).await {
            return;
        }
        send_due(&lastfm.state, store, client, || {
            if stop.load(Ordering::SeqCst) {
                return true;
            }
            // Give starts that settled during a backlog the next turn between batches.
            if !lastfm.state.turn.changing()
                && matches!(lastfm.playing.next(Instant::now()), Taken::Show(_))
            {
                lastfm.wake();
                return true;
            }
            false
        })
        .await;
    }

    fn log_settled_earlier(settled: usize) {
        if settled > 0 {
            info!(
                settled,
                "what became of scrobbles sent earlier is recorded now"
            );
        }
    }

    /// Records the answers to a batch that could not be recorded when they
    /// came. Returns `Some(count)` once nothing is left to record, or `None`
    /// if persisting them failed.
    async fn record_unsettled(
        unsettled: &tokio::sync::Mutex<Vec<(i64, Settled)>>,
        store: &impl ScrobbleStore,
    ) -> Option<usize> {
        let mut unsettled = unsettled.lock().await;
        if unsettled.is_empty() {
            return Some(0);
        }
        if !store.settle(unsettled.clone()).await {
            return None;
        }
        let count = unsettled.len();
        unsettled.clear();
        Some(count)
    }

    enum BatchStep {
        Idle {
            recovered: usize,
        },
        Sent {
            recovered: usize,
            warning: Option<&'static str>,
            sent: Option<(usize, usize)>,
            stop: bool,
        },
    }

    async fn send_one_batch(
        state: &ScrobbleState,
        store: &impl ScrobbleStore,
        client: &impl ScrobbleClient,
    ) -> BatchStep {
        let Some(turn) = state.turn.batch().await else {
            return BatchStep::Idle { recovered: 0 };
        };
        let Some(recovered) = record_unsettled(&state.unsettled, store).await else {
            return BatchStep::Idle { recovered: 0 };
        };
        flush_refused(&turn, state, store).await;
        let Some(session) = store.session().await else {
            return BatchStep::Idle { recovered };
        };
        let Some(from) = session
            .scrobble_from_ms
            .filter(|_| !session.sign_in_again && !state.is_refused(session.key.expose()))
        else {
            return BatchStep::Idle { recovered };
        };
        // This account met its daily limit, was refused or went
        // unanswered: nothing goes until the wait is over, and then the
        // plays held back go first, being the oldest due. Another account
        // signed in since is not held back.
        if state.is_paused(session.account) || store.held_for_import(session.account).await {
            return BatchStep::Idle { recovered };
        }
        let key = SessionKey::new(session.key.expose());
        let due = match store
            .take_due(session.account, from, ritornel_lastfm::MAX_BATCH)
            .await
        {
            Some(due) if !due.is_empty() => due,
            _ => return BatchStep::Idle { recovered },
        };
        let plays: Vec<ToScrobble> = due.iter().map(to_send).collect();
        let now = store.now_ms();
        let (settled, warning, stop): (Vec<(i64, Settled)>, Option<&'static str>, bool) =
            match client.scrobble(&key, &plays).await {
                Ok(outcomes) => {
                    // A play over the daily limit is no answer about it: it
                    // is sent again later, and nothing more is sent now.
                    let mut limited = false;
                    let settled = due
                        .iter()
                        .zip(outcomes)
                        .map(|(due, outcome)| {
                            (
                                due.delivery,
                                match outcome {
                                    Outcome::Unknown => Settled::Unknown(
                                        "Last.fm's answer did not identify this play".to_owned(),
                                    ),
                                    Outcome::Accepted { artist, title } => {
                                        Settled::Accepted { artist, title }
                                    }
                                    Outcome::Ignored { code, message } if code == DAILY_LIMIT => {
                                        limited = true;
                                        Settled::Later {
                                            detail: message,
                                            at_ms: now.saturating_add(DAILY_LIMIT_RETRY_MS),
                                        }
                                    }
                                    Outcome::Ignored { code, message } => Settled::Ignored {
                                        code: i64::from(code),
                                        message,
                                    },
                                },
                            )
                        })
                        .collect();
                    let warning = limited.then(|| {
                        state.pause(session.account, DAILY_LIMIT_WAIT);
                        "Last.fm's daily limit is reached: nothing is scrobbled for an hour"
                    });
                    (settled, warning, limited)
                }
                Err(unsent) => {
                    let (outcome, warning) = match unsent {
                        Unsent::Later(detail) => (
                            Settled::Later {
                                detail,
                                at_ms: now.saturating_add(RETRY_MS),
                            },
                            None,
                        ),
                        Unsent::SignInAgain(detail) => {
                            refuse_key(&turn, state, store, key).await;
                            (
                                Settled::Later {
                                    detail,
                                    at_ms: now.saturating_add(RETRY_MS),
                                },
                                Some(
                                    "Last.fm refused the session: nothing is scrobbled until a \
                                     new sign-in",
                                ),
                            )
                        }
                        // Last.fm refuses the request itself: every batch
                        // would be, so nothing more goes for a while.
                        Unsent::Refused(detail) => {
                            state.pause(session.account, REFUSED_WAIT);
                            (
                                Settled::Refused(detail),
                                Some(
                                    "Last.fm refused the request: nothing is scrobbled for a while",
                                ),
                            )
                        }
                        // No answer: these may have arrived, and wait for
                        // an import to say. The rest wait, so that an
                        // outage does not use up every play waiting.
                        Unsent::Unknown(detail) => {
                            state.pause(session.account, UNANSWERED_WAIT);
                            (
                                Settled::Unknown(detail),
                                Some(
                                    "Last.fm did not answer a batch of scrobbles: nothing more is \
                                     scrobbled for a while",
                                ),
                            )
                        }
                    };
                    (
                        due.iter()
                            .map(|due| (due.delivery, outcome.clone()))
                            .collect(),
                        warning,
                        true,
                    )
                }
            };
        let accepted = settled
            .iter()
            .filter(|(_, s)| matches!(s, Settled::Accepted { .. }))
            .count();
        // Kept to record again, rather than left `sending` until the
        // server starts again.
        if !store.settle(settled.clone()).await {
            *state.unsettled.lock().await = settled;
            return BatchStep::Sent {
                recovered,
                warning,
                sent: None,
                stop: true,
            };
        }
        BatchStep::Sent {
            recovered,
            warning,
            sent: Some((plays.len(), accepted)),
            stop,
        }
    }

    /// Sends what is due, a batch at a time, until nothing is due. Before
    /// each batch the session is read again: signed out, scrobbling turned
    /// off, the session refused or the server stopping, nothing more is
    /// sent, and a new sign-in's key is the one used. The session cannot
    /// change from that read until the batch is recorded, and a change
    /// waiting ends the sending: whoever made it wakes the scrobbler.
    pub(crate) async fn send_due(
        state: &ScrobbleState,
        store: &impl ScrobbleStore,
        client: &impl ScrobbleClient,
        mut stopping: impl FnMut() -> bool,
    ) {
        loop {
            if stopping() {
                return;
            }
            match send_one_batch(state, store, client).await {
                BatchStep::Idle { recovered } => {
                    log_settled_earlier(recovered);
                    return;
                }
                BatchStep::Sent {
                    recovered,
                    warning,
                    sent,
                    stop,
                } => {
                    log_settled_earlier(recovered);
                    if let Some(message) = warning {
                        warn!("{message}");
                    }
                    if let Some((sent, accepted)) = sent {
                        info!(sent, accepted, "plays scrobbled to Last.fm");
                    }
                    if stop {
                        return;
                    }
                }
            }
        }
    }

    /// Keeps a session the listener approved: the account in the library,
    /// made if new, and then the session key in `server.db`, with the receipt
    /// of `command`, the `lastfm.signInFinish` that finished it. The account
    /// is written first, in a `library.db` write of its own, so no
    /// `server.db` write waits behind a long library write. A reused ID is
    /// refused with no session and no receipt kept; the account it may leave
    /// is the one the listener approved, signed out. The caller holds
    /// `Backups::writing_both`.
    pub(crate) fn keep_session(
        server: &ServerStore,
        library: &LibraryStore,
        account: &ritornel_lastfm::Account,
        client: Option<ritornel_engine::Client>,
        command: ritornel_engine::Command,
    ) -> Result<(), ritornel_engine::Error> {
        let id = library
            .history()
            .ensure_service_account(SERVICE, &account.name, client)?;
        server.save_service_session_once(
            (command, LastfmSignInFinish::NAME),
            SERVICE,
            id,
            &account.name,
            &ServiceKey::new(account.key.expose()),
            account.subscriber,
        )
    }

    #[cfg(test)]
    mod tests {
        use std::collections::HashSet;
        use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        use ritornel_contract::Id;
        use ritornel_engine::{Due, ServiceKey, ServiceSession, Settled};
        use ritornel_lastfm::{NotShown, Outcome, Playing, Sent, SessionKey, ToScrobble, Unsent};

        use super::{
            Began, DAILY_LIMIT_RETRY_MS, DAILY_LIMIT_WAIT, Instant, JobSink, Lastfm, REFUSED_WAIT,
            SETTLE, STALE, ScrobbleClient, ScrobbleState, ScrobbleStore, Sink, Slots, Taken,
            UNANSWERED_WAIT, send_due,
        };

        #[test]
        fn backward_clock_step_makes_periodic_import_due() {
            for trigger in [super::Trigger::Timer, super::Trigger::ClientOpened] {
                assert!(!super::due(trigger, Some(1_000), 1_000));
                assert!(super::due(trigger, Some(1_000), 999));
            }
        }

        #[test]
        fn a_read_shows_what_is_missing_only_when_it_listed_all_that_is_held() {
            use ritornel_contract::SyncSummary;
            use ritornel_source::Span;
            let span = Some(Span {
                from_ms: 0,
                to_ms: 1_000,
            });
            let summary = |read, gone| SyncSummary {
                read,
                gone,
                ..SyncSummary::default()
            };
            assert_eq!(super::shows(span, true, &summary(3, 0)), span);
            assert_eq!(super::shows(span, false, &summary(3, 0)), None);
            assert_eq!(super::shows(span, true, &summary(0, 0)), None);
            assert_eq!(super::shows(span, true, &summary(3, 1)), None);
            assert_eq!(super::shows(None, true, &summary(3, 0)), None);
        }

        #[test]
        fn a_sync_observes_cancellation_between_progress_saves() {
            use ritornel_engine::{Command, Fingerprint, NewJob};
            let (core, _scratch) = crate::testing::core();
            let id = |n| Id::from_bytes([n; 16]);
            let command = |n, method| Command {
                id: id(n),
                fingerprint: Fingerprint::of(method, b"{}"),
            };
            let job = core
                .with_stores(|stores| {
                    let store = stores.server();
                    store
                        .start_job(
                            command(1, "lastfm.sync"),
                            "lastfm.sync",
                            NewJob {
                                kind: "lastfm.sync",
                                dedupe_key: "someone".into(),
                                target_kind: "account",
                                target: id(2),
                                params_json: "{}".into(),
                                session: None,
                            },
                        )
                        .unwrap();
                    store.claim_job(id(3)).unwrap().unwrap()
                })
                .unwrap();
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let cancel = core
                .with_stores(|stores| stores.server().job_cancel(job.id, stop).unwrap())
                .unwrap();
            let sink = JobSink {
                core: &core,
                fail_after_batch: None,
                account: id(2),
                job: &job,
                full: false,
                client: None,
                cancel,
                stopped: None,
                batches: 0,
                read: None,
                summary: Default::default(),
                saved: Instant::now(),
            };
            assert!(!sink.stopping());
            core.with_stores(|stores| {
                stores
                    .server()
                    .cancel_job(command(4, "jobs.cancel"), "jobs.cancel", job.public_id)
                    .unwrap()
                    .unwrap()
            })
            .unwrap();
            assert!(sink.stopping());
        }

        #[tokio::test]
        async fn a_sync_asked_for_one_account_is_cancelled_when_another_is_signed_in() {
            use ritornel_engine::{Command, Fingerprint, JobState, NewJob, ServiceKey};
            use ritornel_lastfm::fake::{API_KEY, API_SECRET, FakeLastfm};
            let fake = FakeLastfm::start("another", Vec::new());
            let scratch = crate::testing::Scratch::new();
            let lastfm = Lastfm::new(
                super::super::LastfmRun {
                    credentials: Some(ritornel_lastfm::ApiCredentials::new(API_KEY, API_SECRET)),
                    base_url: Some(fake.base_url()),
                    ..Default::default()
                },
                scratch.path(),
            );
            let (core, _core_scratch) = crate::testing::core_with(crate::dispatch::CoreServices {
                providers: crate::providers::Providers {
                    lastfm: Some(lastfm),
                    ..Default::default()
                },
                ..Default::default()
            });
            let id = |n| Id::from_bytes([n; 16]);
            let job = core
                .with_stores(|stores| {
                    let store = stores.server();
                    // Asked for someone; then another signed in.
                    store
                        .start_job(
                            Command {
                                id: id(1),
                                fingerprint: Fingerprint::of("lastfm.sync", b"{}"),
                            },
                            "lastfm.sync",
                            NewJob {
                                kind: "lastfm.sync",
                                dedupe_key: "someone".into(),
                                target_kind: "account",
                                target: id(2),
                                params_json: "{}".into(),
                                session: None,
                            },
                        )
                        .unwrap();
                    store
                        .save_service_session(
                            "lastfm",
                            id(3),
                            "another",
                            &ServiceKey::new("KEY_B"),
                            false,
                        )
                        .unwrap();
                    store.claim_job(id(4)).unwrap().unwrap()
                })
                .unwrap();
            let public_id = job.public_id;
            super::run_sync(
                &core,
                job,
                &std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )
            .await;
            let ended = core
                .with_stores(|stores| stores.server().job(public_id).unwrap().unwrap())
                .unwrap();
            assert_eq!(ended.state, JobState::Canceled);
            assert!(
                ended
                    .error
                    .as_deref()
                    .is_some_and(|why| why.contains("another")),
                "{:?}",
                ended.error
            );
            // Nothing of the other account's was read.
            assert!(fake.seen().is_empty(), "{:?}", fake.seen());
        }

        #[tokio::test]
        async fn a_sync_cancelled_after_claim_ends_cancelled_without_reading_or_writing() {
            use ritornel_engine::{Command, Fingerprint, JobState, NewJob, ServiceKey};
            use ritornel_lastfm::fake::{API_KEY, API_SECRET, FakeLastfm, FakeScrobble};
            let fake = FakeLastfm::start(
                "someone",
                vec![FakeScrobble::new(
                    1_799_996_400,
                    "Calla Brandt",
                    "Glasshouse",
                    "Low Tide",
                )],
            );
            let scratch = crate::testing::Scratch::new();
            let lastfm = Lastfm::new(
                super::super::LastfmRun {
                    credentials: Some(ritornel_lastfm::ApiCredentials::new(API_KEY, API_SECRET)),
                    base_url: Some(fake.base_url()),
                    ..Default::default()
                },
                scratch.path(),
            );
            let (core, _core_scratch) = crate::testing::core_with(crate::dispatch::CoreServices {
                providers: crate::providers::Providers {
                    lastfm: Some(lastfm),
                    ..Default::default()
                },
                ..Default::default()
            });
            let id = |n| Id::from_bytes([n; 16]);
            let job = core
                .with_stores(|stores| {
                    let store = stores.server();
                    store
                        .save_service_session(
                            "lastfm",
                            id(2),
                            "someone",
                            &ServiceKey::new("KEY_A"),
                            false,
                        )
                        .unwrap();
                    store
                        .start_job(
                            Command {
                                id: id(1),
                                fingerprint: Fingerprint::of("lastfm.sync", b"{}"),
                            },
                            "lastfm.sync",
                            NewJob {
                                kind: "lastfm.sync",
                                dedupe_key: "someone".into(),
                                target_kind: "account",
                                target: id(2),
                                params_json: "{}".into(),
                                session: None,
                            },
                        )
                        .unwrap();
                    let claimed = store.claim_job(id(3)).unwrap().unwrap();
                    let cancelling = store
                        .cancel_job(
                            Command {
                                id: id(4),
                                fingerprint: Fingerprint::of("jobs.cancel", b"{}"),
                            },
                            "jobs.cancel",
                            claimed.public_id,
                        )
                        .unwrap()
                        .unwrap();
                    assert_eq!(cancelling.state, JobState::Canceling);
                    claimed
                })
                .unwrap();
            let public_id = job.public_id;
            super::run_sync(
                &core,
                job,
                &std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )
            .await;
            let ended = core
                .with_stores(|stores| stores.server().job(public_id).unwrap().unwrap())
                .unwrap();
            assert_eq!(ended.state, JobState::Canceled);
            assert!(fake.seen().is_empty(), "{:?}", fake.seen());
        }

        #[test]
        fn of_tracks_skipped_through_only_the_last_is_shown_once_it_settles() {
            let t0 = Instant::now();
            let ms = std::time::Duration::from_millis;
            let id = |n| Id::from_bytes([n; 16]);
            let start = |player, appearance, after| Began {
                player: id(player),
                appearance: id(appearance),
                duration_ms: 200_000,
                at: t0 + ms(after),
            };
            let slots = Slots::default();
            slots.put(start(1, 1, 0));
            slots.put(start(2, 2, 100));
            slots.put(start(1, 3, 200));
            assert_eq!(slots.next(t0 + ms(200)), Taken::Wait(SETTLE - ms(100)));
            let ready = t0 + SETTLE + ms(300);
            let Taken::Show(second) = slots.next(ready) else {
                panic!("second player settled")
            };
            assert_eq!(*second, start(2, 2, 100));
            slots.cancel(id(2));
            assert!(!slots.finish(&second, Some(second.appearance)));
            let Taken::Show(first) = slots.next(ready) else {
                panic!("first player still pending")
            };
            // Even a repeat at the same clock tick supersedes metadata being prepared.
            slots.put(*first);
            assert!(!slots.finish(&first, Some(first.appearance)));
            let Taken::Show(repeat) = slots.next(ready) else {
                panic!("repeat settled")
            };
            assert_eq!(*repeat, start(1, 3, 200));
            assert!(slots.finish(&repeat, Some(repeat.appearance)));
            assert_eq!(slots.next(ready), Taken::Nothing);
            slots.put(start(1, 4, 0));
            slots.put(start(2, 5, 100));
            assert_eq!(slots.next(t0 + STALE + ms(200)), Taken::Nothing);
        }

        fn session(key: &str, on: bool) -> ServiceSession {
            ServiceSession {
                account: Id::from_bytes([7; 16]),
                account_name: "someone".to_owned(),
                key: ServiceKey::new(key),
                subscriber: false,
                signed_in_at_ms: 0,
                scrobble_from_ms: on.then_some(0),
                sign_in_again: false,
            }
        }

        /// A batch of 50 plays, each of its own second.
        fn batch(first: i64) -> Vec<Due> {
            (first..first + 50)
                .map(|n| Due {
                    delivery: n,
                    artist: "Invented Artist".to_owned(),
                    title: format!("Song {n}"),
                    album: None,
                    album_artist: None,
                    track_number: None,
                    duration_ms: None,
                    timestamp_s: 1_800_000_000 + n,
                })
                .collect()
        }

        struct FakeStore {
            sessions: Box<dyn Fn(usize) -> Option<ServiceSession> + Send + Sync>,
            reads: AtomicUsize,
            held: Mutex<HashSet<Id>>,
            max_batches: i64,
            taken: AtomicI64,
            fail_settle: AtomicBool,
            settled_batches: Mutex<Vec<Vec<(i64, Settled)>>>,
            fail_refuse: AtomicBool,
            refuse_attempts: AtomicUsize,
            refused: Mutex<Vec<String>>,
            playing_track: Mutex<Option<(Id, Playing)>>,
            now: i64,
        }

        impl FakeStore {
            fn new(session: ServiceSession) -> Self {
                Self::with_sessions(move |_| Some(session.clone()))
            }

            fn with_sessions(
                sessions: impl Fn(usize) -> Option<ServiceSession> + Send + Sync + 'static,
            ) -> Self {
                Self {
                    sessions: Box::new(sessions),
                    reads: AtomicUsize::new(0),
                    held: Mutex::default(),
                    max_batches: i64::MAX,
                    taken: AtomicI64::new(0),
                    fail_settle: AtomicBool::new(false),
                    settled_batches: Mutex::default(),
                    fail_refuse: AtomicBool::new(false),
                    refuse_attempts: AtomicUsize::new(0),
                    refused: Mutex::default(),
                    playing_track: Mutex::default(),
                    now: 1_000,
                }
            }

            fn max_batches(mut self, max: i64) -> Self {
                self.max_batches = max;
                self
            }

            fn hold_account(&self, account: Id) {
                self.held.lock().unwrap().insert(account);
            }

            fn release_account(&self, account: Id) {
                self.held.lock().unwrap().remove(&account);
            }
        }

        impl ScrobbleStore for FakeStore {
            async fn session(&self) -> Option<ServiceSession> {
                let read = self.reads.fetch_add(1, Ordering::SeqCst);
                let mut current = (self.sessions)(read)?;
                if self
                    .refused
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|key| key == current.key.expose())
                {
                    current.sign_in_again = true;
                }
                Some(current)
            }

            async fn held_for_import(&self, account: Id) -> bool {
                self.held.lock().unwrap().contains(&account)
            }

            async fn plan_deliveries(&self, _: Id, _: i64) -> bool {
                true
            }

            async fn take_due(&self, _: Id, _: i64, _: usize) -> Option<Vec<Due>> {
                let n = self.taken.fetch_add(1, Ordering::SeqCst) + 1;
                (n <= self.max_batches).then(|| batch(n * 100))
            }

            async fn settle(&self, settled: Vec<(i64, Settled)>) -> bool {
                if self.fail_settle.load(Ordering::SeqCst) {
                    return false;
                }
                self.settled_batches.lock().unwrap().push(settled);
                true
            }

            async fn refuse_session(&self, key: &SessionKey) -> bool {
                self.refuse_attempts.fetch_add(1, Ordering::SeqCst);
                if self.fail_refuse.load(Ordering::SeqCst) {
                    return false;
                }
                self.refused.lock().unwrap().push(key.expose().to_owned());
                true
            }

            async fn playing(&self, _: Id) -> Option<(Id, Playing)> {
                self.playing_track.lock().unwrap().clone()
            }

            fn now_ms(&self) -> i64 {
                self.now
            }
        }

        type Respond =
            Box<dyn Fn(&SessionKey, &[ToScrobble]) -> Result<Sent, Unsent> + Send + Sync>;

        struct FakeClient {
            sent_keys: Mutex<Vec<String>>,
            respond: Respond,
            now_playing_calls: AtomicUsize,
            fail_now_playing: AtomicBool,
        }

        impl FakeClient {
            fn new(
                respond: impl Fn(&SessionKey, &[ToScrobble]) -> Result<Sent, Unsent>
                + Send
                + Sync
                + 'static,
            ) -> Self {
                Self {
                    sent_keys: Mutex::default(),
                    respond: Box::new(respond),
                    now_playing_calls: AtomicUsize::new(0),
                    fail_now_playing: AtomicBool::new(false),
                }
            }

            fn accept_all() -> Self {
                Self::new(|_, plays| {
                    Ok(plays
                        .iter()
                        .map(|play| Outcome::Accepted {
                            artist: play.artist.clone(),
                            title: play.title.clone(),
                        })
                        .collect())
                })
            }

            fn sent_count(&self) -> usize {
                self.sent_keys.lock().unwrap().len()
            }
        }

        impl ScrobbleClient for FakeClient {
            async fn scrobble(
                &self,
                key: &SessionKey,
                plays: &[ToScrobble],
            ) -> Result<Sent, Unsent> {
                self.sent_keys.lock().unwrap().push(key.expose().to_owned());
                (self.respond)(key, plays)
            }

            async fn now_playing(&self, _: &SessionKey, _: &Playing) -> Result<(), NotShown> {
                self.now_playing_calls.fetch_add(1, Ordering::SeqCst);
                if self.fail_now_playing.load(Ordering::SeqCst) {
                    return Err(NotShown::SignInAgain("invalid session key".to_owned()));
                }
                Ok(())
            }
        }

        /// Sends three batches' worth of plays, with the session as
        /// `sessions` says before each read of it, and the server stopping
        /// once `stop_after` batches are sent. Returns the keys each batch
        /// went out with.
        async fn run(
            sessions: impl Fn(usize) -> Option<ServiceSession> + Send + Sync + 'static,
            stop_after: usize,
        ) -> Vec<String> {
            let state = ScrobbleState::default();
            let store = FakeStore::with_sessions(sessions).max_batches(3);
            let client = FakeClient::accept_all();
            send_due(&state, &store, &client, || {
                client.sent_count() >= stop_after
            })
            .await;
            client.sent_keys.into_inner().unwrap()
        }

        #[tokio::test(start_paused = true)]
        async fn a_play_over_the_daily_limit_is_sent_again_later_and_one_too_old_is_not() {
            let state = ScrobbleState::default();
            let account = session("KEY_A", true).account;
            let store = FakeStore::new(session("KEY_A", true));
            let client = FakeClient::new(|_, plays: &[ToScrobble]| {
                Ok(plays
                    .iter()
                    .enumerate()
                    .map(|(n, _)| Outcome::Ignored {
                        code: if n == 0 { 3 } else { 5 },
                        message: if n == 0 { "too old" } else { "daily limit" }.to_owned(),
                    })
                    .collect())
            });
            send_due(&state, &store, &client, || false).await;
            // The limit is reached: nothing more is sent, however often it
            // is woken, until the wait is over.
            assert_eq!(client.sent_count(), 1);
            assert_eq!(state.paused_remaining(account), Some(DAILY_LIMIT_WAIT));
            let first = store.settled_batches.lock().unwrap().remove(0);
            assert_eq!(first.len(), 50);
            assert!(matches!(&first[0].1, Settled::Ignored { code: 3, .. }));
            for (_, later) in &first[1..] {
                assert!(
                    matches!(later, Settled::Later { at_ms, .. } if *at_ms == 1_000 + DAILY_LIMIT_RETRY_MS),
                    "{later:?}"
                );
            }
            send_due(&state, &store, &client, || false).await;
            assert_eq!(client.sent_count(), 1);
            tokio::time::advance(DAILY_LIMIT_WAIT).await;
            send_due(&state, &store, &client, || false).await;
            assert_eq!(client.sent_count(), 2);
        }

        #[tokio::test(start_paused = true)]
        async fn retry_at_clock_end_saturates() {
            // The daily limit, then a batch to send again, then the session
            // refused.
            for unsent in [
                None,
                Some(Unsent::Later("503 Service Unavailable".to_owned())),
                Some(Unsent::SignInAgain("invalid session key".to_owned())),
            ] {
                let state = ScrobbleState::default();
                let mut store = FakeStore::new(session("KEY_A", true)).max_batches(1);
                store.now = i64::MAX - 1;
                let client = FakeClient::new(move |_, plays: &[ToScrobble]| match &unsent {
                    None => Ok(plays
                        .iter()
                        .map(|_| Outcome::Ignored {
                            code: 5,
                            message: "daily limit".to_owned(),
                        })
                        .collect()),
                    Some(unsent) => Err(unsent.clone()),
                });
                send_due(&state, &store, &client, || false).await;
                let settled = store.settled_batches.lock().unwrap();
                assert_eq!(settled.len(), 1);
                assert_eq!(settled[0].len(), 50);
                for (_, later) in &settled[0] {
                    assert!(
                        matches!(
                            later,
                            Settled::Later {
                                at_ms: i64::MAX,
                                ..
                            }
                        ),
                        "{later:?}"
                    );
                }
            }
        }

        #[tokio::test(start_paused = true)]
        async fn one_accounts_pause_does_not_hold_back_another() {
            let state = ScrobbleState::default();
            let another = Id::from_bytes([8; 16]);
            state.pause(another, DAILY_LIMIT_WAIT);
            let store = FakeStore::new(session("KEY_B", true));
            let client = FakeClient::accept_all();
            send_due(&state, &store, &client, || client.sent_count() >= 1).await;
            assert_eq!(client.sent_count(), 1);
        }

        #[tokio::test(start_paused = true)]
        async fn a_request_refused_whole_stops_the_sending_and_pauses_it() {
            let state = ScrobbleState::default();
            let account = session("KEY_A", true).account;
            let store = FakeStore::new(session("KEY_A", true));
            let client = FakeClient::new(|_, _| Err(Unsent::Refused("Invalid API key".to_owned())));
            send_due(&state, &store, &client, || false).await;
            assert_eq!(client.sent_count(), 1);
            assert_eq!(state.paused_remaining(account), Some(REFUSED_WAIT));
            // A request refused is not the session refused.
            assert!(store.refused.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn what_could_not_be_recorded_is_recorded_before_anything_more_is_sent() {
            let state = ScrobbleState::default();
            let store = FakeStore::new(session("KEY_A", true)).max_batches(2);
            store.fail_settle.store(true, Ordering::SeqCst);
            let client = FakeClient::accept_all();
            // The first batch's answers cannot be recorded: nothing more
            // goes, and they are kept.
            send_due(&state, &store, &client, || false).await;
            assert_eq!(
                (client.sent_count(), store.taken.load(Ordering::SeqCst)),
                (1, 1)
            );
            assert_eq!(state.unsettled.lock().await.len(), 50);
            // Still failing, nothing is sent, nor taken.
            send_due(&state, &store, &client, || false).await;
            assert_eq!(
                (client.sent_count(), store.taken.load(Ordering::SeqCst)),
                (1, 1)
            );
            // Once they can be, they are recorded first, and only then is
            // the next batch sent: no play is sent twice.
            store.fail_settle.store(false, Ordering::SeqCst);
            send_due(&state, &store, &client, || false).await;
            assert_eq!(client.sent_count(), 2);
            let recorded: Vec<Vec<i64>> = store
                .settled_batches
                .lock()
                .unwrap()
                .iter()
                .map(|batch| batch.iter().map(|(row, _)| *row).collect())
                .collect();
            assert_eq!(recorded.len(), 2);
            assert_eq!(recorded[0], (100..150).collect::<Vec<_>>());
            assert_eq!(recorded[1], (200..250).collect::<Vec<_>>());
            assert!(state.unsettled.lock().await.is_empty());
        }

        #[tokio::test(start_paused = true)]
        async fn a_batch_that_goes_unanswered_stops_the_sending_and_the_rest_wait() {
            let state = ScrobbleState::default();
            let account = session("KEY_A", true).account;
            let store = FakeStore::new(session("KEY_A", true)).max_batches(3);
            let client = FakeClient::new(|_, _| Err(Unsent::Unknown("502 Bad Gateway".to_owned())));
            send_due(&state, &store, &client, || false).await;
            // One batch may have arrived and is not sent again here; the
            // others were not taken, and wait.
            assert_eq!(
                (client.sent_count(), store.taken.load(Ordering::SeqCst)),
                (1, 1)
            );
            let settled = &store.settled_batches.lock().unwrap()[0];
            assert_eq!(settled.len(), 50);
            assert!(
                settled
                    .iter()
                    .all(|(_, s)| matches!(s, Settled::Unknown(_)))
            );
            assert_eq!(state.paused_remaining(account), Some(UNANSWERED_WAIT));
        }

        #[tokio::test]
        async fn nothing_is_sent_from_a_restored_library_until_an_import_has_run() {
            let state = ScrobbleState::default();
            let account = session("KEY_A", true).account;
            let store = FakeStore::new(session("KEY_A", true)).max_batches(1);
            store.hold_account(account);
            let client = FakeClient::accept_all();
            // Nothing is even taken, so nothing waiting is withdrawn or
            // marked as sending.
            send_due(&state, &store, &client, || false).await;
            assert_eq!(
                (store.taken.load(Ordering::SeqCst), client.sent_count()),
                (0, 0)
            );
            store.release_account(account);
            send_due(&state, &store, &client, || false).await;
            assert_eq!(client.sent_count(), 1);
        }

        #[tokio::test]
        async fn one_accounts_restore_hold_does_not_hold_back_another() {
            let state = ScrobbleState::default();
            let held_account = Id::from_bytes([8; 16]);
            let store = FakeStore::new(session("KEY_A", true));
            store.hold_account(held_account);
            let client = FakeClient::accept_all();
            send_due(&state, &store, &client, || client.sent_count() >= 1).await;
            assert_eq!(client.sent_count(), 1);
        }

        #[tokio::test]
        async fn a_sign_out_waits_for_the_batch_on_its_way_and_nothing_leaves_after_it() {
            struct GatedClient {
                state: Arc<ScrobbleState>,
                sent: Arc<AtomicUsize>,
                entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
            }

            impl ScrobbleClient for GatedClient {
                async fn scrobble(
                    &self,
                    _: &SessionKey,
                    plays: &[ToScrobble],
                ) -> Result<Sent, Unsent> {
                    if self.sent.fetch_add(1, Ordering::SeqCst) == 0 {
                        if let Some(entered) = self.entered.lock().unwrap().take() {
                            let _ = entered.send(());
                        }
                        while !self.state.turn.changing() {
                            tokio::task::yield_now().await;
                        }
                    }
                    Ok(plays
                        .iter()
                        .map(|play| Outcome::Accepted {
                            artist: play.artist.clone(),
                            title: play.title.clone(),
                        })
                        .collect())
                }

                async fn now_playing(&self, _: &SessionKey, _: &Playing) -> Result<(), NotShown> {
                    Ok(())
                }
            }

            let state = Arc::new(ScrobbleState::default());
            let signed_in = Arc::new(AtomicBool::new(true));
            let sent = Arc::new(AtomicUsize::new(0));
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let store = Arc::new(
                FakeStore::with_sessions({
                    let signed_in = Arc::clone(&signed_in);
                    move |_| {
                        signed_in
                            .load(Ordering::SeqCst)
                            .then(|| session("KEY_A", true))
                    }
                })
                .max_batches(3),
            );
            let scrobbler = tokio::spawn({
                let (state, store, sent) =
                    (Arc::clone(&state), Arc::clone(&store), Arc::clone(&sent));
                async move {
                    let client = GatedClient {
                        state: Arc::clone(&state),
                        sent,
                        entered: Mutex::new(Some(entered_tx)),
                    };
                    send_due(&state, &*store, &client, || false).await;
                }
            });
            entered_rx.await.unwrap();
            // The sign-out, as the call makes it: it waits for the batch on
            // its way, and once it is done nothing more leaves.
            {
                let _held = state.turn.change().await;
                // The batch on its way was sent and recorded before the
                // change went ahead.
                assert_eq!(sent.load(Ordering::SeqCst), 1);
                assert_eq!(store.settled_batches.lock().unwrap().len(), 1);
                signed_in.store(false, Ordering::SeqCst);
            }
            scrobbler.await.unwrap();
            assert_eq!(sent.load(Ordering::SeqCst), 1);
        }

        #[tokio::test]
        async fn every_batch_goes_out_with_the_session_as_it_is_then() {
            // Untouched, all three go out.
            assert_eq!(
                run(|_| Some(session("KEY_A", true)), usize::MAX)
                    .await
                    .len(),
                3
            );
            // Turned off after the first batch: nothing more is sent.
            assert_eq!(
                run(|read| Some(session("KEY_A", read == 0)), usize::MAX).await,
                ["KEY_A"]
            );
            // Signed out after the first batch: nothing more is sent.
            assert_eq!(
                run(
                    |read| (read == 0).then(|| session("KEY_A", true)),
                    usize::MAX
                )
                .await,
                ["KEY_A"]
            );
            // Signed in again as a new session: the next batch goes out
            // with the new key.
            assert_eq!(
                run(
                    |read| Some(session(if read == 0 { "KEY_A" } else { "KEY_B" }, true)),
                    usize::MAX
                )
                .await,
                ["KEY_A", "KEY_B", "KEY_B"]
            );
            // The server stopping after the first batch: nothing more.
            assert_eq!(run(|_| Some(session("KEY_A", true)), 1).await, ["KEY_A"]);
        }

        #[tokio::test(start_paused = true)]
        async fn second_accounts_pause_does_not_clear_first_accounts_pause() {
            let state = ScrobbleState::default();
            let account_a = Id::from_bytes([7; 16]);
            let account_b = Id::from_bytes([8; 16]);
            let session_a = ServiceSession {
                account: account_a,
                ..session("KEY_A", true)
            };
            let session_b = ServiceSession {
                account: account_b,
                ..session("KEY_B", true)
            };
            let store_a = FakeStore::new(session_a.clone());
            let limit_client = FakeClient::new(|_, plays| {
                Ok(plays
                    .iter()
                    .map(|_| Outcome::Ignored {
                        code: 5,
                        message: "daily limit".to_owned(),
                    })
                    .collect())
            });
            send_due(&state, &store_a, &limit_client, || false).await;
            assert_eq!(limit_client.sent_count(), 1);
            assert_eq!(state.paused_remaining(account_a), Some(DAILY_LIMIT_WAIT));

            // Switching to B and hitting an unanswered batch pauses B without
            // erasing A's remaining hour-long daily-limit pause.
            let store_b = FakeStore::new(session_b);
            let fail_client =
                FakeClient::new(|_, _| Err(Unsent::Unknown("502 Bad Gateway".to_owned())));
            send_due(&state, &store_b, &fail_client, || false).await;
            assert_eq!(fail_client.sent_count(), 1);
            assert_eq!(state.paused_remaining(account_b), Some(UNANSWERED_WAIT));
            assert_eq!(state.paused_remaining(account_a), Some(DAILY_LIMIT_WAIT));

            // Switching back to A within the hour sends nothing until A's wait expires.
            let accept = FakeClient::accept_all();
            send_due(&state, &store_a, &accept, || false).await;
            assert_eq!(accept.sent_count(), 0);
            tokio::time::advance(UNANSWERED_WAIT).await;
            assert_eq!(state.paused_remaining(account_b), None);
            send_due(&state, &store_a, &accept, || false).await;
            assert_eq!(accept.sent_count(), 0);
            tokio::time::advance(DAILY_LIMIT_WAIT - UNANSWERED_WAIT).await;
            send_due(&state, &store_a, &accept, || accept.sent_count() >= 1).await;
            assert_eq!(accept.sent_count(), 1);
        }

        #[tokio::test]
        async fn refused_session_key_stays_suppressed_until_refusal_is_recorded() {
            let scratch = crate::testing::Scratch::new();
            let lastfm = Lastfm::new(Default::default(), scratch.path());
            let store = FakeStore::new(session("KEY_A", true));
            store.fail_refuse.store(true, Ordering::SeqCst);
            let appearance = Id::from_bytes([0x41; 16]);
            *store.playing_track.lock().unwrap() = Some((
                appearance,
                Playing {
                    artist: "Invented Artist".to_owned(),
                    title: "Now Playing".to_owned(),
                    album: None,
                    album_artist: None,
                    track_number: None,
                    duration_ms: None,
                },
            ));

            let client = FakeClient::accept_all();
            client.fail_now_playing.store(true, Ordering::SeqCst);

            let player = Id::from_bytes([0x42; 16]);
            let now = Instant::now();
            let stop = AtomicBool::new(false);
            lastfm.playing.put(Began {
                player,
                appearance,
                duration_ms: 180_000,
                at: now - SETTLE,
            });
            super::show_settled(&lastfm, &store, Some(&client), || now, &stop).await;
            assert_eq!(client.now_playing_calls.load(Ordering::SeqCst), 1);
            assert_eq!(store.refuse_attempts.load(Ordering::SeqCst), 1);
            assert!(store.refused.lock().unwrap().is_empty());
            assert!(lastfm.state.is_refused("KEY_A"));

            // With the refusal write still failing, scrobbling retries the write
            // and never takes or sends a batch using the rejected key.
            send_due(&lastfm.state, &store, &client, || false).await;
            assert_eq!(client.sent_count(), 0);
            assert_eq!(store.taken.load(Ordering::SeqCst), 0);
            assert_eq!(store.refuse_attempts.load(Ordering::SeqCst), 2);

            // A follow-up Now Playing start is suppressed too.
            lastfm.playing.put(Began {
                player,
                appearance,
                duration_ms: 180_000,
                at: now - SETTLE,
            });
            super::show_settled(&lastfm, &store, Some(&client), || now, &stop).await;
            assert_eq!(client.now_playing_calls.load(Ordering::SeqCst), 1);
            assert_eq!(store.refuse_attempts.load(Ordering::SeqCst), 3);

            // Once the store recovers, `flush_refused` persists `sign_in_again`
            // before `session()` is read, clears the in-memory suppression, and
            // still sends zero batches.
            store.fail_refuse.store(false, Ordering::SeqCst);
            send_due(&lastfm.state, &store, &client, || false).await;
            assert_eq!(store.refused.lock().unwrap().as_slice(), ["KEY_A"]);
            assert!(!lastfm.state.is_refused("KEY_A"));
            assert_eq!(client.sent_count(), 0);
        }

        #[tokio::test]
        async fn scrobble_once_refusal_retry_serializes_with_same_key_sign_in() {
            use ritornel_lastfm::fake::{API_KEY, API_SECRET, FakeLastfm, SESSION_KEY};

            struct GatedRefuseStore {
                inner: super::CoreScrobbleStore,
                refuse_calls: AtomicUsize,
                gate: Mutex<
                    Option<(
                        tokio::sync::oneshot::Sender<()>,
                        tokio::sync::oneshot::Receiver<()>,
                    )>,
                >,
            }

            impl ScrobbleStore for GatedRefuseStore {
                async fn session(&self) -> Option<ServiceSession> {
                    self.inner.session().await
                }

                async fn held_for_import(&self, account: Id) -> bool {
                    self.inner.held_for_import(account).await
                }

                async fn plan_deliveries(&self, account: Id, from_ms: i64) -> bool {
                    self.inner.plan_deliveries(account, from_ms).await
                }

                async fn take_due(
                    &self,
                    account: Id,
                    from_ms: i64,
                    limit: usize,
                ) -> Option<Vec<Due>> {
                    self.inner.take_due(account, from_ms, limit).await
                }

                async fn settle(&self, settled: Vec<(i64, Settled)>) -> bool {
                    self.inner.settle(settled).await
                }

                async fn refuse_session(&self, key: &SessionKey) -> bool {
                    self.refuse_calls.fetch_add(1, Ordering::SeqCst);
                    let gate = self.gate.lock().unwrap().take();
                    if let Some((started, release)) = gate {
                        let _ = started.send(());
                        let _ = release.await;
                    }
                    self.inner.refuse_session(key).await
                }

                async fn playing(&self, appearance: Id) -> Option<(Id, Playing)> {
                    self.inner.playing(appearance).await
                }

                fn now_ms(&self) -> i64 {
                    self.inner.now_ms()
                }
            }

            let fake = FakeLastfm::start("listener", Vec::new());
            let (core, scratch) = crate::testing::core();
            let core = Arc::new(core);
            let account_id = Id::from_bytes([0x51; 16]);
            core.with_stores(|stores| {
                stores
                    .server()
                    .save_service_session(
                        super::SERVICE,
                        account_id,
                        "listener",
                        &ServiceKey::new(SESSION_KEY),
                        false,
                    )
                    .unwrap();
            })
            .unwrap();

            let lastfm = Arc::new(Lastfm::new(
                super::super::LastfmRun {
                    credentials: Some(ritornel_lastfm::ApiCredentials::new(API_KEY, API_SECRET)),
                    base_url: Some(fake.base_url()),
                    ..Default::default()
                },
                scratch.path(),
            ));
            let sign_in_id = Id::from_bytes([0x52; 16]);
            lastfm.begin_sign_in(sign_in_id).await.unwrap();
            lastfm.state.note_refused(SessionKey::new(SESSION_KEY));

            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            let store = Arc::new(GatedRefuseStore {
                inner: super::CoreScrobbleStore(Arc::clone(&core)),
                refuse_calls: AtomicUsize::new(0),
                gate: Mutex::new(Some((started_tx, release_rx))),
            });

            let stop = Arc::new(AtomicBool::new(false));
            let scrobble_task = {
                let (lastfm, store, stop) =
                    (Arc::clone(&lastfm), Arc::clone(&store), Arc::clone(&stop));
                tokio::spawn(async move {
                    super::scrobble_once(&lastfm, store.as_ref(), &stop).await;
                })
            };
            started_rx.await.unwrap();

            // A concurrent sign-in that receives the same session key must wait
            // on the session turn until the in-flight refusal write completes,
            // so the stale refusal cannot set `sign_in_again = 1` afterward.
            let sign_in_core = Arc::clone(&core);
            let sign_in_lastfm = Arc::clone(&lastfm);
            let sign_in_task = tokio::spawn(async move {
                sign_in_lastfm
                    .finish_sign_in(sign_in_id, move |account| {
                        let core = Arc::clone(&sign_in_core);
                        async move {
                            tokio::task::spawn_blocking(move || {
                                core.with_stores(|stores| {
                                    stores
                                        .server()
                                        .save_service_session(
                                            super::SERVICE,
                                            account_id,
                                            &account.name,
                                            &ServiceKey::new(account.key.expose()),
                                            account.subscriber,
                                        )
                                        .unwrap();
                                })
                                .unwrap();
                            })
                            .await
                            .unwrap();
                            Ok(())
                        }
                    })
                    .await
            });

            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !lastfm.state.turn.changing() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("same-key sign-in should wait behind the in-flight refusal turn");

            release_tx.send(()).unwrap();
            scrobble_task.await.unwrap();
            assert_eq!(
                sign_in_task.await.unwrap().unwrap(),
                Some("listener".to_owned())
            );

            let saved = core
                .with_stores(|stores| {
                    stores
                        .server()
                        .service_session(super::SERVICE)
                        .unwrap()
                        .unwrap()
                })
                .unwrap();
            assert!(!saved.sign_in_again);
            assert!(!lastfm.state.is_refused(SESSION_KEY));
            assert_eq!(store.refuse_calls.load(Ordering::SeqCst), 1);
        }

        #[tokio::test]
        async fn delayed_sign_in_finish_preserves_newer_pending_sign_in() {
            use ritornel_lastfm::fake::{API_KEY, API_SECRET};
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
            let release_rx = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
            let tokens = Arc::new(AtomicUsize::new(0));
            let server = tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let entered_tx = Arc::clone(&entered_tx);
                    let release_rx = Arc::clone(&release_rx);
                    let tokens = Arc::clone(&tokens);
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 1024];
                        loop {
                            let n = stream.read(&mut chunk).await.unwrap_or(0);
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&chunk[..n]);
                            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        let req = String::from_utf8_lossy(&buf);
                        let body = if req.contains("method=auth.getToken") {
                            let idx = tokens.fetch_add(1, Ordering::SeqCst) + 1;
                            format!(r#"{{"token":"tok{idx}"}}"#)
                        } else if req.contains("token=tok1") {
                            if let Some(tx) = entered_tx.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                            if let Some(rx) = release_rx.lock().await.take() {
                                let _ = rx.await;
                            }
                            r#"{"session":{"name":"old-user","key":"k1","subscriber":0}}"#
                                .to_owned()
                        } else {
                            r#"{"session":{"name":"new-user","key":"k2","subscriber":0}}"#
                                .to_owned()
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\n\
                             content-type: application/json\r\n\
                             content-length: {}\r\n\
                             connection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    });
                }
            });

            let scratch = crate::testing::Scratch::new();
            let lastfm = Arc::new(Lastfm::new(
                super::super::LastfmRun {
                    credentials: Some(ritornel_lastfm::ApiCredentials::new(API_KEY, API_SECRET)),
                    base_url: Some(format!("http://{addr}/2.0/")),
                    ..Default::default()
                },
                scratch.path(),
            ));

            let first = Id::from_bytes([0x61; 16]);
            let second = Id::from_bytes([0x62; 16]);
            lastfm.begin_sign_in(first).await.unwrap();

            let finish_first = {
                let lastfm = Arc::clone(&lastfm);
                tokio::spawn(
                    async move { lastfm.finish_sign_in(first, |_| async { Ok(()) }).await },
                )
            };

            tokio::time::timeout(std::time::Duration::from_secs(5), entered_rx)
                .await
                .expect("first finish_sign_in did not reach auth.getSession")
                .unwrap();

            // A replacement sign-in starts while the first finish is waiting on
            // HTTP; when the delayed first finish commits, it must preserve the
            // newer pending sign-in so the replacement does not fail NotFound.
            lastfm.begin_sign_in(second).await.unwrap();
            release_tx.send(()).unwrap();

            assert_eq!(
                finish_first.await.unwrap().unwrap(),
                Some("old-user".to_owned())
            );
            let second_result = lastfm
                .finish_sign_in(second, |_| async { Ok(()) })
                .await
                .unwrap();
            assert_eq!(second_result, Some("new-user".to_owned()));
            server.abort();
        }
    }
}

/// The task that scrobbles: it wakes when a listen has been delivered,
/// when a track begins to play, when a client opens, or every minute; tells
/// Last.fm what is playing, starts an import if one is due, and sends what
/// is due.
#[derive(Debug)]
pub(crate) struct Scrobbler {
    core: Arc<Core>,
    stop: Arc<AtomicBool>,
    task: Option<JoinHandle<()>>,
}

impl Scrobbler {
    /// Starts the task on the current Tokio runtime, on a server built with
    /// Last.fm.
    pub(crate) fn start(core: Arc<Core>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        #[cfg(feature = "lastfm")]
        let task = core.lastfm().is_some().then(|| {
            let (core, stop) = (Arc::clone(&core), Arc::clone(&stop));
            tokio::spawn(async move { scrobble(core, stop).await })
        });
        #[cfg(not(feature = "lastfm"))]
        let task = None;
        Self { core, stop, task }
    }

    /// Stops the task and waits for it: it ends after the batch it is
    /// sending.
    pub(crate) async fn stop(mut self) {
        self.signal();
        if let Some(task) = self.task.take()
            && let Err(error) = task.await
            && error.is_panic()
        {
            tracing::error!(%error, "the Last.fm scrobbler task panicked");
        }
    }

    fn signal(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.core.wake_scrobbler();
    }
}

impl Drop for Scrobbler {
    fn drop(&mut self) {
        self.signal();
    }
}

#[cfg(feature = "lastfm")]
async fn scrobble(core: Arc<Core>, stop: Arc<AtomicBool>) {
    let mut first = true;
    while !stop.load(Ordering::SeqCst) {
        let Some(lastfm) = core.lastfm() else {
            return;
        };
        let store = CoreScrobbleStore(Arc::clone(&core));
        // First, as it is about now and the rest can wait.
        let wait = show_settled(
            lastfm,
            &store,
            lastfm.client().ok(),
            std::time::Instant::now,
            &stop,
        )
        .await
        .unwrap_or(IDLE);
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let core_for_import = Arc::clone(&core);
        if let Err(error) = tokio::task::spawn_blocking(move || {
            if let Some(lastfm) = core_for_import.lastfm() {
                import_tick(&core_for_import, lastfm, first);
            }
        })
        .await
            && error.is_panic()
        {
            tracing::error!(%error, "a Last.fm auto-import check panicked");
        }
        if stop.load(Ordering::SeqCst) {
            break;
        }
        scrobble_once(lastfm, &store, &stop).await;
        first = false;
        let notified = lastfm.wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let _ = tokio::time::timeout(wait, notified).await;
    }
}
