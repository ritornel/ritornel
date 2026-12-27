//! `lookups.status`: how far the online lookups are, and what is in their way.
//! It reads what is stored and what the three tasks hold in memory, and starts,
//! wakes and changes nothing. See "Lookups status" in
//! docs/internals/contract.md.

use ritornel_contract::{
    ArtworkStage, CreditsStage, IdentificationStage, LookupActivity, LookupRest, LookupState,
    LookupToken, LookupsStatus, RpcError,
};
use ritornel_engine::LibraryStore;
use tokio::time::Instant;

use super::playback::refused;
use super::{Core, Stores};
use crate::crediting::tally;
use crate::identifying::Online;
use crate::lookup_job::{Doing, Handover, has_job};
use crate::providers::CREDIT_SOURCES;

impl Core {
    /// `lookups.status`. The addresses of the services are left out when
    /// `show_addresses` is false: one may name a server on the listener's own
    /// network.
    pub(super) fn lookups_status(
        &self,
        stores: &Stores,
        show_addresses: bool,
    ) -> Result<LookupsStatus, RpcError> {
        let keys: Vec<&str> = CREDIT_SOURCES.iter().map(|known| known.key).collect();
        let (identification, tally, kinds) = self.library(stores, |library| {
            let identification = self.identification_stage(stores, library)?;
            Ok((
                identification,
                tally(self, library, &keys).map_err(refused)?,
                crate::artwork::tally(self, library).map_err(refused)?,
            ))
        })?;
        let providers = &self.services.providers;
        let services = providers.lookups.iter().cloned();
        let services = services.map(|mut service| {
            let key = &*service.key;
            if tally.denied.contains(key) {
                service.token = Some(LookupToken::Refused);
            }
            service.resting = tally.rests.get(key).map(|until| LookupRest {
                ends_at_ms: self.unix_ms(*until),
            });
            service.url.value.take_if(|_| !show_addresses);
            service
        });
        let credits = providers.credits.as_ref();
        let is_on = credits.is_some_and(|credits| !credits.is_off());
        let handover = &self.crediting().handover;
        Ok(LookupsStatus {
            enabled: providers.enabled.clone(),
            services: services.collect(),
            identification,
            credits: CreditsStage {
                albums: tally.albums,
                services: tally.services,
                activity: self.activity(stores, Some(crate::crediting::JOB), is_on, handover)?,
            },
            artwork: Some(ArtworkStage {
                kinds,
                activity: self.activity(
                    stores,
                    None,
                    providers.artwork.is_some(),
                    &self.artwork().handover,
                )?,
                search_by_names: providers.search_by_names.clone(),
            }),
        })
    }

    fn identification_stage(
        &self,
        stores: &Stores,
        library: &LibraryStore,
    ) -> Result<IdentificationStage, RpcError> {
        let online = self.services.providers.online.as_ref();
        let pending = self.identifying().pending();
        let pending = pending.as_ref().map(|(_, pending)| &**pending);
        let pending = pending.zip(online.map(Online::versions));
        let counts = library.identification_counts(pending).map_err(refused)?;
        let handover = &self.identifying().handover;
        Ok(IdentificationStage {
            releases: counts.releases,
            undecided: counts.undecided,
            decisions: counts.decisions,
            outstanding: if online.is_some() {
                counts.outstanding
            } else {
                Some(0)
            },
            activity: self.activity(
                stores,
                Some(crate::identifying::JOB),
                online.is_some(),
                handover,
            )?,
        })
    }

    /// What a stage does now, which may have a job.
    fn activity(
        &self,
        stores: &Stores,
        job: Option<&str>,
        is_on: bool,
        handover: &Handover,
    ) -> Result<LookupActivity, RpcError> {
        let has_job = match job {
            Some(job) => has_job(stores.server(), job).map_err(refused)?,
            None => false,
        };
        let (state, next_at_ms) = match handover.doing() {
            _ if !is_on => (LookupState::Off, None),
            // Until its job begins, a task has a time to look for one again.
            _ if has_job => (LookupState::Running, None),
            Doing::Asking => (LookupState::Running, None),
            Doing::WaitingUntil(at) => (LookupState::Waiting, Some(self.unix_ms(at))),
            Doing::Nothing => (LookupState::Idle, None),
        };
        Ok(LookupActivity { state, next_at_ms })
    }

    /// A moment of the tasks' timers, by the clock of this run.
    fn unix_ms(&self, at: Instant) -> u64 {
        let now = Instant::now();
        let millis = |far: std::time::Duration| i64::try_from(far.as_millis()).unwrap_or(i64::MAX);
        let now_ms = self.clock_ms();
        let at_ms = match at.checked_duration_since(now) {
            Some(ahead) => now_ms.saturating_add(millis(ahead)),
            None => now_ms.saturating_sub(millis(now.saturating_duration_since(at))),
        };
        u64::try_from(at_ms).unwrap_or(0)
    }
}
