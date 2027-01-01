//! Whether a service may be asked now: what the operator paused, a rest that a service
//! asked for, and one that the hub takes from a service that gives no answers.

use std::collections::{BTreeMap, BTreeSet};
#[cfg(any(feature = "musicbrainz", feature = "itunes"))]
use std::time::Duration;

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

/// How many of the requests since its last answer have reached a service that is taken to
/// be in trouble. One may have been cut off as the network went.
#[cfg(any(feature = "musicbrainz", feature = "itunes"))]
const REACHED: u32 = 2;

/// How long a service is left alone the first time that no connection to it came about, and
/// four times as long each time after that, up to an hour. Mostly this machine has no
/// network, as when it has just woken, and the service was asked nothing. After the first
/// rest one more try is enough for the next.
#[cfg(any(feature = "musicbrainz", feature = "itunes"))]
const UNREACHED_REST: Duration = Duration::from_secs(30);

/// The key of a source.
type Key = &'static str;

/// How often a service gave no usable answer since its last.
#[cfg(any(feature = "musicbrainz", feature = "itunes"))]
#[derive(Debug, Default)]
struct Silence {
    /// Tries of either kind, since it was last left alone for an hour.
    unanswered: u32,
    /// Those that reached it.
    reached: u32,
    /// Those in a row at which no connection came about.
    unreached: u32,
}

#[derive(Debug, Default)]
pub(crate) struct Availability {
    #[cfg(any(feature = "musicbrainz", feature = "itunes"))]
    silence: BTreeMap<Key, Silence>,
    /// Until when a service is left alone that gave no answers or could not be reached.
    pub(crate) rests: BTreeMap<Key, Instant>,
    /// A provider cooldown applies independently of the hub circuit.
    pub(crate) provider: BTreeMap<Key, Instant>,
    pub(crate) pauses: ritornel_engine::provider_state::Pauses,
    /// Those that refused the listener's credential. Nothing is asked with it again before
    /// the server restarts or there is another.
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

    /// Until when a service in trouble is left alone, which another start goes on with. One
    /// that was not reached may be by then, on another network.
    #[cfg(any(feature = "musicbrainz", feature = "itunes"))]
    pub(crate) fn kept_rest(&self, service: Key) -> Option<Instant> {
        let silence = self.silence.get(service);
        let is_in_trouble = silence.is_some_and(|of| of.reached >= REACHED);
        self.rests.get(service).copied().filter(|_| is_in_trouble)
    }

    /// Lets a service be asked again that refused the listener's credential, as there is
    /// another.
    pub(crate) fn forget_refusal(&mut self, service: &str) {
        self.denied.remove(service);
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
        let silence = self.silence.entry(service).or_default();
        let Some(error) = error else {
            *silence = Silence::default();
            return None;
        };
        if is_refusal {
            self.denied.insert(service);
            return Some(format!(
                "{error}: its token is not used again until the server restarts or is given another"
            ));
        }
        silence.unanswered += 1;
        if error.is_unreached() {
            silence.unreached += 1;
        } else {
            silence.unreached = 0;
            silence.reached += 1;
        }
        let rest = if silence.reached < REACHED {
            let times = silence.unreached.checked_sub(UNANSWERED_IN_A_ROW)?;
            RETRY_AFTER.min(UNREACHED_REST * 4_u32.saturating_pow(times))
        } else if silence.unanswered < UNANSWERED_IN_A_ROW {
            return None;
        } else {
            silence.unanswered = 0;
            RETRY_AFTER
        };
        self.rests.insert(service, Instant::now() + rest);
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
        core.provider_hints().changed();
        if let Some(until) = rests_until {
            core.provider_hints().rests_until(until);
        }
        // What each stage has ready may wait by now.
        core.reconciler().wake_all();
    }
    outage
}

#[cfg(all(test, feature = "musicbrainz"))]
mod tests {
    use ritornel_musicbrainz::MusicBrainz;
    use ritornel_source::{Catalogue, Priority};

    use super::*;

    const HOUR: u64 = 60 * 60;

    /// What comes of a request where nobody listens.
    async fn unreached() -> SourceError {
        // No test is ever given this port, so it stays without a listener.
        let nobody = MusicBrainz::on_loopback("http://127.0.0.1:1/").unwrap();
        let question = nobody.disc("49HHV7Eb8UKF3aQiNmu1GR8vKTY-");
        let failed = nobody.ask(&question, Priority::Background).await;
        let failed = failed.unwrap_err();
        assert!(failed.is_unreached(), "{failed}");
        failed
    }

    /// How many seconds the service is left alone after each of these, in a row and without
    /// waiting. 0 is that it may be asked again at once.
    fn rests<'a>(
        availability: &mut Availability,
        answers: impl IntoIterator<Item = Option<&'a SourceError>>,
    ) -> Vec<u64> {
        let rests = answers.into_iter().map(|error| {
            let is_left_alone = availability.count("tin", false, error).is_some();
            let rest = availability.hub_opens(Instant::now(), "tin").unwrap() - Instant::now();
            if is_left_alone { rest.as_secs() } else { 0 }
        });
        rests.collect()
    }

    #[tokio::test]
    async fn rests_grow_while_nobody_is_reached() {
        let unreached = unreached().await;
        tokio::time::pause();
        let mut availability = Availability::default();
        let grown = [0, 0, 0, 0, 30, 120, 480, 1920, HOUR, HOUR];
        for _ in 0..2 {
            assert_eq!(rests(&mut availability, [Some(&unreached); 10]), grown);
            // An answer has it begin again.
            assert_eq!(rests(&mut availability, [None]), [0]);
        }
    }

    /// It has had the requests.
    #[tokio::test(start_paused = true)]
    async fn service_that_fails_is_left_alone_for_an_hour() {
        let failed = SourceError::source("failed (500)");
        let mut availability = Availability::default();
        let every_fifth = [0, 0, 0, 0, HOUR, 0, 0, 0, 0, HOUR];
        assert_eq!(rests(&mut availability, [Some(&failed); 10]), every_fifth);
    }

    /// As when the network goes while a request is under way.
    #[tokio::test]
    async fn request_cut_off_as_the_network_goes_is_forgiven() {
        let (unreached, failed) = (unreached().await, SourceError::source("failed (500)"));
        let (unreached, failed) = (Some(&unreached), Some(&failed));
        tokio::time::pause();
        let mut availability = Availability::default();
        let away = [
            failed, unreached, unreached, unreached, unreached, unreached,
        ];
        assert_eq!(rests(&mut availability, away), [0, 0, 0, 0, 0, 30]);
        // The network is back, and the service in trouble.
        assert_eq!(rests(&mut availability, [failed]), [HOUR]);
    }

    /// It has one round more than it had, and is asked no more than that.
    #[tokio::test]
    async fn service_that_refuses_connections_and_requests_is_in_trouble() {
        let (unreached, failed) = (unreached().await, SourceError::source("failed (500)"));
        let (unreached, failed) = (Some(&unreached), Some(&failed));
        tokio::time::pause();
        let round = [unreached, unreached, unreached, unreached, failed];
        let mut availability = Availability::default();
        assert_eq!(rests(&mut availability, round), [0; 5]);
        for _ in 0..3 {
            assert_eq!(rests(&mut availability, round), [0, 0, 0, 0, HOUR]);
        }
    }
}
