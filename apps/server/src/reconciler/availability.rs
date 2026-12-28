//! Whether a service may be asked now: what the operator paused, a rest that a service
//! asked for, and one that the hub takes from a service that gives no answers.

use std::collections::{BTreeMap, BTreeSet};

#[cfg(any(feature = "musicbrainz", feature = "itunes"))]
use ritornel_source::Error as SourceError;
use tokio::time::Instant;

#[cfg(any(feature = "musicbrainz", feature = "itunes"))]
use super::RETRY_AFTER;
#[cfg(any(feature = "musicbrainz", feature = "itunes"))]
use crate::dispatch::{Core, lock};

/// How many requests in a row may get no usable answer before a service is left alone:
/// one that is down gives none to any. There is none when it cannot be reached, refuses
/// or does not reply in time, once the client has tried as often as it does, or when its
/// reply cannot be read. That it has no such thing is an answer.
#[cfg(any(feature = "musicbrainz", feature = "itunes"))]
const UNANSWERED_IN_A_ROW: u32 = 5;

/// The key of a source.
type Key = &'static str;

#[derive(Debug, Default)]
pub(crate) struct Availability {
    /// How many requests in a row each service gave no usable answer to.
    #[cfg(any(feature = "musicbrainz", feature = "itunes"))]
    unanswered: BTreeMap<Key, u32>,
    /// Until when a service is left alone that answered none of five in a row.
    pub(crate) rests: BTreeMap<Key, Instant>,
    /// A provider cooldown applies independently of the hub circuit.
    pub(crate) provider: BTreeMap<Key, Instant>,
    pub(crate) pauses: ritornel_engine::provider_state::Pauses,
    /// Those that refused the listener's credential. It is read when the server
    /// starts, so nothing is asked with it again before that.
    pub(crate) denied: BTreeSet<Key>,
}

impl Availability {
    /// The hub can stop requests independently of a provider's quota.
    pub(crate) fn hub_opens(&self, now: Instant, service: &str) -> Option<Instant> {
        if self.pauses.contains(service) || self.denied.contains(service) {
            return None;
        }
        Some(self.rests.get(service).copied().unwrap_or(now).max(now))
    }

    /// When a service may be asked. `None` while only the listener can change that. Short
    /// waits are left to the gate.
    pub(crate) fn opens(&self, now: Instant, service: &str) -> Option<Instant> {
        let hub = self.hub_opens(now, service)?;
        let provider = self.provider.get(service).copied();
        let provider = provider.filter(|at| *at > now + ritornel_source::LISTENER_WAITS);
        Some(hub.max(provider.unwrap_or(now)))
    }

    /// Until when each service is left alone that is, whoever says so.
    pub(crate) fn resting(&self, now: Instant) -> BTreeMap<Key, Instant> {
        let mut resting = self.rests.clone();
        for (&service, &until) in &self.provider {
            let at = resting.entry(service).or_insert(until);
            *at = (*at).max(until);
        }
        resting.retain(|_, until| *until > now);
        resting
    }

    /// Counts what came of a request, which may be that the service refuses the
    /// listener's credential. Says why the service is left alone from here on, if
    /// it is.
    #[cfg(any(feature = "musicbrainz", feature = "itunes"))]
    fn count(
        &mut self,
        service: Key,
        is_refusal: bool,
        error: Option<&SourceError>,
    ) -> Option<String> {
        let unanswered = self.unanswered.entry(service).or_default();
        let Some(error) = error else {
            *unanswered = 0;
            return None;
        };
        if is_refusal {
            self.denied.insert(service);
            return Some(format!(
                "{error}: its token is not used again until the server restarts"
            ));
        }
        *unanswered += 1;
        if *unanswered < UNANSWERED_IN_A_ROW {
            return None;
        }
        *unanswered = 0;
        self.rests.insert(service, Instant::now() + RETRY_AFTER);
        Some(error.to_string())
    }
}

/// Counts what came of a request to a service, and tells clients when the service is
/// left alone from here on. Says why, if it is.
#[cfg(any(feature = "musicbrainz", feature = "itunes"))]
pub(crate) fn note_answer(
    core: &Core,
    service: Key,
    is_refusal: bool,
    error: Option<&SourceError>,
) -> Option<String> {
    let (outage, rests_until) = {
        let mut availability = lock(&core.reconciler().availability);
        let outage = availability.count(service, is_refusal, error);
        // A refused token leaves the time of an earlier rest, which is over.
        let rest = availability.rests.get(service).copied();
        (outage, rest.filter(|until| *until > Instant::now()))
    };
    if outage.is_some() {
        core.lookups_changed();
        if let Some(until) = rests_until {
            core.lookup_hints().rests_until(until);
        }
        // What each stage has ready may wait by now.
        core.reconciler().wake_all();
    }
    outage
}
