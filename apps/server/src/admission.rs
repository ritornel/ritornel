//! The server's side of outbound admission. The client owns the queue and the
//! monotonic clock. Only pauses and absolute deadlines survive a restart.

use std::sync::{Arc, Weak};
use std::time::Duration;

use ritornel_source::client::{Control, Gate};
use ritornel_source::{BoxFuture, Error};
use tokio::time::Instant;
use tracing::warn;

use crate::dispatch::{Core, lock};
use crate::reconciler::note_answer;

#[derive(Debug)]
struct Bucket {
    core: Weak<Core>,
    service: &'static str,
    scope: String,
}

/// A change of MusicBrainz mirror changes the quota, not the catalog.
/// Do not store a private endpoint, path or credential in the bucket key.
fn scope(core: &Core, key: &str) -> String {
    if key == "musicbrainz"
        && let Some(address) = core
            .services
            .providers
            .lookups
            .iter()
            .find(|of| of.key == key)
            .and_then(|of| of.url.value.as_deref())
        && let Ok(url) = url::Url::parse(address)
    {
        let origin = url.origin().ascii_serialization();
        return format!("{key}/{}", blake3::hash(origin.as_bytes()));
    }
    key.to_owned()
}

pub(crate) fn bind(core: &Arc<Core>) -> Result<(), ritornel_engine::Error> {
    let providers = &core.services.providers;
    let catalog = providers
        .catalogue
        .iter()
        .map(|of| (of.description().key, of.gate()));
    let credits = providers
        .credits
        .iter()
        .flat_map(|of| &of.sources)
        .map(|of| (of.description().key, of.gate()));
    let pictures = providers
        .artwork
        .iter()
        .flat_map(|of| &of.sources)
        .map(|of| (of.description().key, of.gate()));
    core.with_stores(|stores| {
        let server = stores.server();
        let mut state = lock(&core.reconciler().availability);
        state.pauses = server.provider_pauses();
        let mut bound = std::collections::BTreeSet::new();
        for (service, gate) in catalog.chain(credits).chain(pictures) {
            let Some(gate) = gate else { continue };
            if !bound.insert(std::ptr::from_ref(gate)) {
                continue;
            }
            let scope = scope(core, service);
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
                        core.lookup_hints().rests_until(until);
                    }
                    _ => {
                        state.rests.insert(service, until);
                        core.lookup_hints().rests_until(until);
                    }
                }
            }
            let bucket = Bucket {
                core: Arc::downgrade(core),
                service,
                scope,
            };
            gate.bind(Arc::new(bucket), global, search);
        }
        Ok(())
    })
    .ok_or(ritornel_engine::Error::Invalid("server store closed"))?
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
        let mut services = core.services.providers.lookups.iter();
        if core.is_stopping()
            || crate::artwork::superseded()
            || !services.any(|of| of.key == self.service && of.on.value)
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
            core.lookup_hints().rests_until(until);
            core.lookups_changed();
        }
        self.save(if search { "search" } else { "provider" }, until)
    }

    fn outcome(&self, error: Option<&Error>) -> BoxFuture<'static, ()> {
        if let Some(core) = self.core.upgrade()
            && !core.is_stopping()
        {
            let denied = error.is_some_and(Error::is_denied)
                && core.services.providers.takes_token(self.service);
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
