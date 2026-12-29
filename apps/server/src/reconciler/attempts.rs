//! What failed or was put off, each by the whole need, and when it may be asked for
//! again. A failure is kept in `server.db`, so that a restart asks no sooner.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use ritornel_engine::needs::Need;
use ritornel_engine::provider_state::{AttemptKey, Failure};
use tokio::time::Instant;
use tracing::{debug, warn};

use super::RETRY_AFTER;
use crate::dispatch::{Core, lock};

/// What became of a need when it was tried last.
#[derive(Debug, Clone, Copy)]
struct Attempt {
    /// When it failed, unless it was only put off.
    failed_at: Option<Instant>,
    until: Instant,
}

#[derive(Debug, Default)]
pub(crate) struct Attempts(Mutex<BTreeMap<AttemptKey, Attempt>>);

fn key_of(need: &Need) -> AttemptKey {
    AttemptKey {
        subject: need.subject.to_string(),
        provider: need.provider.clone(),
        operation: need.operation.to_string(),
        input_version: need.input_version.as_bytes().to_vec(),
    }
}

impl Attempts {
    /// Takes in what failed before the server started.
    #[cfg(any(feature = "musicbrainz", feature = "itunes"))]
    pub(crate) fn load(&self, failures: Vec<(AttemptKey, Failure)>, now_ms: i64) {
        let now = Instant::now();
        let mut attempts = lock(&self.0);
        attempts.extend(failures.into_iter().map(|(key, failure)| {
            let ahead = failure.retry_at_ms.saturating_sub(now_ms).max(0);
            let ahead = std::time::Duration::from_millis(ahead.unsigned_abs());
            let attempt = Attempt {
                failed_at: Some(now),
                // No clock that was set back makes it longer.
                until: now + ahead.min(RETRY_AFTER),
            };
            (key, attempt)
        }));
    }

    /// Until when this is not to be asked for, if it is not now.
    pub(crate) fn until(&self, need: &Need) -> Option<Instant> {
        let attempt = lock(&self.0).get(&key_of(need)).copied();
        attempt.map(|of| of.until).filter(|at| *at > Instant::now())
    }

    /// When this failed last. It is asked for again after what did not fail, so that what
    /// always fails keeps nothing else waiting.
    pub(crate) fn failed_at(&self, need: &Need) -> Option<Instant> {
        lock(&self.0).get(&key_of(need))?.failed_at
    }

    /// Has this asked for no sooner than then, though it has not failed.
    pub(crate) fn put_off(&self, need: &Need, until: Instant) {
        let mut attempts = lock(&self.0);
        // One that has not failed says nothing once its time is over.
        let now = Instant::now();
        attempts.retain(|_, of| of.failed_at.is_some() || of.until > now);
        let failed_at = attempts.get(&key_of(need)).and_then(|of| of.failed_at);
        attempts.insert(key_of(need), Attempt { failed_at, until });
    }

    /// Notes that this failed, and has it tried again in an hour.
    pub(crate) async fn failed(&self, core: &Arc<Core>, need: &Need, why: String) {
        let key = key_of(need);
        let now = Instant::now();
        let is_first = {
            let mut attempts = lock(&self.0);
            // What is over or of another input holds nothing back.
            attempts.retain(|_, of| of.until + RETRY_AFTER > now);
            let attempt = Attempt {
                failed_at: Some(now),
                until: now + RETRY_AFTER,
            };
            attempts.insert(key.clone(), attempt);
            let alike =
                |of: &AttemptKey| (&of.provider, &of.operation) == (&key.provider, &key.operation);
            let failed = attempts.iter().filter(|(_, of)| of.failed_at.is_some());
            failed.filter(|(key, _)| alike(key)).count() == 1
        };
        // Said once of many, without what it was about.
        let (service, operation) = (&key.provider, &key.operation);
        if is_first {
            warn!(service, operation, error = %why, "a lookup failed: next try in an hour");
        } else {
            debug!(service, operation, subject = key.subject, error = %why, "a lookup failed");
        }
        let failed_at_ms = core.clock_ms();
        let failure = Failure {
            failed_at_ms,
            failure: why,
            retry_at_ms: failed_at_ms.saturating_add(RETRY_AFTER.as_millis() as i64),
        };
        record(core, key, Some(failure)).await;
    }

    /// Notes that this was answered.
    pub(crate) async fn answered(&self, core: &Arc<Core>, need: &Need) {
        let key = key_of(need);
        let before = lock(&self.0).remove(&key);
        if before.is_some_and(|of| of.failed_at.is_some()) {
            record(core, key, None).await;
        }
    }
}

async fn record(core: &Arc<Core>, mut key: AttemptKey, failure: Option<Failure>) {
    // Scope both writes and clears without changing the provider shown in diagnostics.
    if let Some(origin) = core.providers().origin_hash(&key.provider) {
        key.input_version.extend_from_slice(origin.as_bytes());
    }
    let done = core.run_in_flight(move |core| {
        core.with_stores(|stores| stores.server().record_attempt(key, failure))
    });
    if let Some(Err(error)) = done.await.flatten() {
        warn!(%error, "what came of a lookup could not be saved");
    }
}

#[cfg(test)]
mod tests {
    #[cfg(any(feature = "musicbrainz", feature = "itunes"))]
    use std::time::Duration;

    use ritornel_contract::Id;
    use ritornel_engine::needs::{InputVersion, Operation, SubjectId};

    use super::*;

    fn need(input: &str) -> Need {
        Need {
            subject: SubjectId::Release(Id::from_bytes([1; 16])),
            provider: "tin".to_owned(),
            operation: Operation::Identify,
            input_version: InputVersion::of([input.as_bytes()]),
        }
    }

    fn stored(core: &Core) -> Vec<(AttemptKey, Failure)> {
        let read = core.with_stores(|stores| stores.server().provider_failures(0));
        read.unwrap().unwrap()
    }

    #[tokio::test]
    async fn failure_holds_back_its_own_input_alone() {
        let (core, _scratch) = crate::testing::core();
        let attempts = &core.reconciler().attempts;
        attempts
            .failed(&core, &need("a"), "timeout".to_owned())
            .await;
        assert!(attempts.until(&need("a")).is_some());
        assert!(attempts.until(&need("b")).is_none());
        let [(key, failure)] = &stored(&core)[..] else {
            panic!("not one failure");
        };
        assert_eq!(
            (key.operation.as_str(), failure.failure.as_str()),
            ("identify", "timeout")
        );
        attempts.answered(&core, &need("a")).await;
        assert!(attempts.until(&need("a")).is_none());
        assert_eq!(stored(&core), []);
    }

    /// Nor does one that a clock that is right by now had far ahead.
    #[cfg(any(feature = "musicbrainz", feature = "itunes"))]
    #[tokio::test]
    async fn restart_reads_failures_and_waits_an_hour_at_most() {
        let (core, _scratch) = crate::testing::core();
        let now_ms = core.clock_ms();
        for (input, ahead) in [("a", 60_000), ("b", 86_400_000), ("c", -1)] {
            let failure = Failure {
                failed_at_ms: now_ms - 1,
                failure: "timeout".to_owned(),
                retry_at_ms: now_ms + ahead,
            };
            record(&core, key_of(&need(input)), Some(failure)).await;
        }
        let attempts = &core.reconciler().attempts;
        let failures = core.with_stores(|stores| stores.server().provider_failures(now_ms));
        attempts.load(failures.unwrap().unwrap(), now_ms);
        let wait = |input| attempts.until(&need(input)).map(|at| at - Instant::now());
        assert!(wait("a").unwrap() <= Duration::from_secs(60));
        let longest = wait("b").unwrap();
        assert!(longest <= RETRY_AFTER && longest > RETRY_AFTER / 2);
        assert_eq!(wait("c"), None);
        assert_eq!(stored(&core).len(), 2);
    }

    /// As for a request that a cooldown stopped.
    #[tokio::test]
    async fn need_that_is_put_off_has_not_failed() {
        let (core, _scratch) = crate::testing::core();
        let attempts = &core.reconciler().attempts;
        let until = Instant::now() + RETRY_AFTER;
        attempts.put_off(&need("a"), until);
        assert_eq!(attempts.until(&need("a")), Some(until));
        assert_eq!(attempts.failed_at(&need("a")), None);
        assert_eq!(stored(&core), []);
        // It is forgotten after that, also where nothing ever fails.
        tokio::time::pause();
        tokio::time::advance(RETRY_AFTER).await;
        attempts.put_off(&need("b"), Instant::now() + RETRY_AFTER);
        assert_eq!(lock(&attempts.0).len(), 1);
    }
}
