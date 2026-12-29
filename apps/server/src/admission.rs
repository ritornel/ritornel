//! The server's side of outbound admission. The client owns the queue and the
//! monotonic clock. Only pauses and absolute deadlines survive a restart.

use std::sync::{Arc, Weak};
use std::time::Duration;

use ritornel_engine::ServerStore;
use ritornel_source::client::{Control, Gate};
use ritornel_source::{BoxFuture, Error};
use tokio::time::Instant;
use tracing::warn;

use crate::dispatch::{Core, lock};
use crate::providers::Providers;
use crate::reconciler::note_answer;

#[derive(Debug)]
struct Bucket {
    core: Weak<Core>,
    service: &'static str,
    scope: String,
}

/// Takes in what an operator paused and what failed before the server started.
pub(crate) fn load(core: &Core) -> Result<(), ritornel_engine::Error> {
    let loaded = core.with_stores(|stores| {
        let server = stores.server();
        lock(&core.reconciler().availability).pauses = server.provider_pauses();
        let now_ms = core.clock_ms();
        let providers = core.providers();
        let mut failures = Vec::new();
        for (mut key, failure) in server.provider_failures(now_ms)? {
            if let Some(origin) = providers.origin_hash(&key.provider) {
                let Some(input) = key.input_version.strip_suffix(origin.as_bytes()) else {
                    // Coverage reads the store directly. Clear other origins and legacy keys.
                    server.record_attempt(key, None)?;
                    continue;
                };
                key.input_version.truncate(input.len());
            }
            failures.push((key, failure));
        }
        core.reconciler().attempts.load(failures, now_ms);
        bind(core, server, &providers)
    });
    loaded.ok_or(ritornel_engine::Error::Invalid("server store closed"))?
}

/// Has the allowance of each client go by what an operator says and by the waits that are
/// stored, unless it does already. These may not be in force yet.
pub(crate) fn bind(
    core: &Core,
    server: &ServerStore,
    providers: &Providers,
) -> Result<(), ritornel_engine::Error> {
    for (service, gate) in providers.gates() {
        if gate.is_bound() {
            continue;
        }
        let scope = match providers.origin_hash(service) {
            Some(origin) => format!("{service}/{origin}"),
            None => service.to_owned(),
        };
        let waits = server.provider_waits(&scope)?;
        let now = Instant::now();
        let clock = core.clock_ms();
        let latest = clock.saturating_add(Gate::MAX_WAIT.as_millis() as i64);
        if waits
            .iter()
            .any(|w| w.cause != "hub" && w.until_ms > latest)
        {
            warn!(service, "saved provider wait limited to 24 hours");
            server.limit_provider_waits(scope.clone(), latest)?;
        }
        let (mut global, mut search) = (now, now);
        let mut state = lock(&core.reconciler().availability);
        for wait in waits {
            let deadline = match wait.cause.as_str() {
                "hub" => wait.until_ms,
                _ => wait.until_ms.min(latest),
            };
            let ms = deadline.saturating_sub(clock);
            if ms <= 0 {
                continue;
            }
            let until = now + Duration::from_millis(ms as u64);
            match wait.cause.as_str() {
                "search" => search = until,
                "provider" => {
                    global = until;
                    state.provider.insert(service, until);
                    core.provider_hints().rests_until(until);
                }
                _ => {
                    state.rests.insert(service, until);
                    core.provider_hints().rests_until(until);
                }
            }
        }
        drop(state);
        let bucket = Bucket {
            core: core.weak(),
            service,
            scope,
        };
        gate.bind(Arc::new(bucket), global, search);
    }
    Ok(())
}

impl Bucket {
    fn save(&self, cause: &'static str, until: Instant) -> BoxFuture<'static, ()> {
        let Some(core) = self.core.upgrade() else {
            return Box::pin(async {});
        };
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Box::pin(async {});
        }
        let ms = remaining.as_nanos().div_ceil(1_000_000);
        let deadline = core
            .clock_ms()
            .saturating_add(i64::try_from(ms).unwrap_or(i64::MAX));
        let scope = self.scope.clone();
        // Start before returning. Cancellation of the caller cannot cancel this
        // write, and shutdown drains it before closing server.db.
        let saved = core.run_in_flight(move |core| {
            core.with_stores(|stores| stores.server().wait_until(scope, cause, deadline))
        });
        Box::pin(async move {
            if let Some(Err(error)) = saved.await.flatten() {
                warn!(%error, "a provider wait could not be saved");
            }
        })
    }
}

impl Control for Bucket {
    fn check(&self) -> Result<(), Error> {
        let core = self.core.upgrade().ok_or_else(|| Error::held(None))?;
        if core.is_stopping()
            || crate::artwork::superseded(&core)
            || !core.providers().is_on(self.service)
        {
            return Err(Error::held(None));
        }
        let now = Instant::now();
        let state = lock(&core.reconciler().availability);
        let opens = state
            .hub_opens(now, self.service)
            .ok_or_else(|| Error::held(None))?;
        if opens > now {
            return Err(Error::held(Some(opens - now)));
        }
        Ok(())
    }

    fn wait(&self, search: bool, until: Instant) -> BoxFuture<'static, ()> {
        if !search
            && until > Instant::now()
            && let Some(core) = self.core.upgrade()
        {
            lock(&core.reconciler().availability)
                .provider
                .entry(self.service)
                .and_modify(|at| *at = (*at).max(until))
                .or_insert(until);
            core.provider_hints().rests_until(until);
            core.provider_hints().changed();
            // What each stage has ready may wait by now.
            if until > Instant::now() + ritornel_source::LISTENER_WAITS {
                core.reconciler().wake_all();
            }
        }
        self.save(if search { "search" } else { "provider" }, until)
    }

    fn outcome(&self, error: Option<&Error>) -> BoxFuture<'static, ()> {
        if let Some(core) = self.core.upgrade()
            && !core.is_stopping()
        {
            let denied =
                error.is_some_and(Error::is_denied) && core.providers().takes_token(self.service);
            if let Some(why) = note_answer(&core, self.service, denied, error) {
                warn!(service = self.service, %why, "provider requests suspended");
                if !denied
                    && let Some(&until) = lock(&core.reconciler().availability)
                        .rests
                        .get(self.service)
                {
                    return self.save("hub", until);
                }
            }
        }
        Box::pin(async {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What each stage has ready may wait by now. A short wait is the gate's own.
    #[tokio::test]
    async fn long_wait_has_every_stage_planned_again() {
        let (core, _scratch) = crate::testing::core();
        let bucket = Bucket {
            core: Arc::downgrade(&core),
            service: "tin",
            scope: "tin".to_owned(),
        };
        let mut woken = core.reconciler().woken();
        for (seconds, is_woken) in [(5, false), (120, true)] {
            woken.borrow_and_update();
            let until = Instant::now() + Duration::from_secs(seconds);
            bucket.wait(false, until).await;
            assert_eq!(woken.has_changed().unwrap(), is_woken, "{seconds} seconds");
        }
    }
}
