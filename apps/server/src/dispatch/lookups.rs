//! `lookups.status`: how far the online lookups are, and what is in their way.
//! It reads what is stored and what the two tasks hold in memory, and starts,
//! wakes and changes nothing. See "Lookups status" in
//! docs/internals/contract.md.

use ritornel_contract::{
    CreditsStage, IdentificationStage, LookupActivity, LookupRest, LookupService, LookupState,
    LookupToken, LookupsStatus, RpcError, Setting,
};
use ritornel_engine::LibraryStore;
use tokio::time::Instant;

use super::album_credits::SERVICES;
use super::playback::refused;
use super::settings::set_by;
use super::{Core, Stores};
use crate::config::{Lookups, MusicBrainzServer, Origins};
use crate::crediting::{DiscogsRun, tally};
use crate::identifying::Online;
use crate::lookup_job::{Doing, Handover, has_job};

/// What the settings of this run have of the lookups. It holds until the server
/// starts again.
#[derive(Debug)]
pub(crate) struct LookupRun {
    enabled: Setting<bool>,
    /// Each with its address, which is not for every caller.
    services: Vec<LookupService>,
}

impl Default for LookupRun {
    fn default() -> Self {
        Self::new(
            Lookups::default(),
            &MusicBrainzServer::default(),
            &DiscogsRun::default(),
            &Origins::default(),
        )
    }
}

impl LookupRun {
    pub(crate) fn new(
        lookups: Lookups,
        musicbrainz: &MusicBrainzServer,
        discogs: &DiscogsRun,
        origins: &Origins,
    ) -> Self {
        Self {
            enabled: Setting {
                value: lookups.enabled,
                set_by: set_by(origins.lookups_enabled),
            },
            services: services(lookups, musicbrainz, discogs, origins),
        }
    }
}

/// The services of this build, in the order they are asked.
#[cfg(feature = "musicbrainz")]
fn services(
    lookups: Lookups,
    musicbrainz: &MusicBrainzServer,
    discogs: &DiscogsRun,
    origins: &Origins,
) -> Vec<LookupService> {
    use ritornel_contract::OptionalSetting;

    #[cfg(not(feature = "discogs"))]
    let _ = discogs;
    let millis = |pace: std::time::Duration| u64::try_from(pace.as_millis()).unwrap_or(u64::MAX);
    vec![
        LookupService {
            key: ritornel_musicbrainz::KEY.to_owned(),
            name: ritornel_musicbrainz::NAME.to_owned(),
            on: Setting {
                value: lookups.musicbrainz,
                set_by: set_by(origins.lookups_musicbrainz),
            },
            token: None,
            pace_ms: millis(musicbrainz.pace()),
            url: OptionalSetting {
                value: Some(musicbrainz.url().to_owned()),
                set_by: set_by(origins.musicbrainz_url),
            },
            resting: None,
        },
        #[cfg(feature = "discogs")]
        LookupService {
            key: ritornel_discogs::KEY.to_owned(),
            name: ritornel_discogs::NAME.to_owned(),
            on: Setting {
                value: lookups.discogs,
                set_by: set_by(origins.lookups_discogs),
            },
            token: Some(discogs.token_state()),
            pace_ms: millis(ritornel_discogs::PACE),
            url: OptionalSetting {
                value: Some(ritornel_discogs::BASE_URL.to_owned()),
                set_by: set_by(None),
            },
            resting: None,
        },
    ]
}

#[cfg(not(feature = "musicbrainz"))]
fn services(_: Lookups, _: &MusicBrainzServer, _: &DiscogsRun, _: &Origins) -> Vec<LookupService> {
    Vec::new()
}

impl Core {
    /// `lookups.status`. The addresses of the services are left out when
    /// `show_addresses` is false: one may name a server on the listener's own
    /// network.
    pub(super) fn lookups_status(
        &self,
        stores: &Stores,
        show_addresses: bool,
    ) -> Result<LookupsStatus, RpcError> {
        let keys: Vec<&str> = SERVICES.iter().map(|known| known.key).collect();
        let (identification, tally) = self.library(stores, |library| {
            let identification = self.identification_stage(stores, library)?;
            Ok((
                identification,
                tally(self, library, &keys).map_err(refused)?,
            ))
        })?;
        let services = self.services.lookups.services.iter().cloned();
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
        let credits = self.services.credits.as_ref();
        let is_on = credits.is_some_and(|credits| !credits.is_off());
        let handover = &self.crediting().handover;
        Ok(LookupsStatus {
            enabled: self.services.lookups.enabled.clone(),
            services: services.collect(),
            identification,
            credits: CreditsStage {
                albums: tally.albums,
                services: tally.services,
                activity: self.activity(stores, crate::crediting::JOB, is_on, handover)?,
            },
        })
    }

    fn identification_stage(
        &self,
        stores: &Stores,
        library: &LibraryStore,
    ) -> Result<IdentificationStage, RpcError> {
        let online = self.services.online.as_ref();
        let pending = self.identifying().pending();
        let pending = pending.as_deref().zip(online.map(Online::versions));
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
            activity: self.activity(stores, crate::identifying::JOB, online.is_some(), handover)?,
        })
    }

    /// What the stage of this job does now.
    fn activity(
        &self,
        stores: &Stores,
        job: &str,
        is_on: bool,
        handover: &Handover,
    ) -> Result<LookupActivity, RpcError> {
        let has_job = has_job(stores.server(), job).map_err(refused)?;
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
        let now_ms = self.clock.now_ms();
        let at_ms = match at.checked_duration_since(now) {
            Some(ahead) => now_ms.saturating_add(millis(ahead)),
            None => now_ms.saturating_sub(millis(now.saturating_duration_since(at))),
        };
        u64::try_from(at_ms).unwrap_or(0)
    }
}
