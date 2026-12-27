//! `lookups.status`: how far the online lookups are, and what is in their way.
//! It reads what is stored and what the three tasks hold in memory, and starts,
//! wakes and changes nothing. See "Lookups status" in
//! docs/internals/contract.md.

use ritornel_contract::{
    ArtworkStage, CreditsStage, IdentificationStage, LookupActivity, LookupRest, LookupService,
    LookupState, LookupToken, LookupsStatus, RpcError, Setting,
};
use ritornel_engine::LibraryStore;
use tokio::time::Instant;

use super::album_credits::SERVICES;
use super::playback::refused;
use super::settings::set_by;
use super::{Core, Stores};
use crate::config::{Lookups, MusicBrainzServer, Origins};
use crate::covers::ArtistKeys;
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
    /// Whether iTunes is asked by names, in a build that has it.
    search_by_names: Option<Setting<bool>>,
}

impl Default for LookupRun {
    fn default() -> Self {
        Self::new(
            Lookups::default(),
            &MusicBrainzServer::default(),
            &DiscogsRun::default(),
            &ArtistKeys::default(),
            &Origins::default(),
        )
    }
}

impl LookupRun {
    pub(crate) fn new(
        lookups: Lookups,
        musicbrainz: &MusicBrainzServer,
        discogs: &DiscogsRun,
        artists: &ArtistKeys,
        origins: &Origins,
    ) -> Self {
        Self {
            enabled: Setting {
                value: lookups.enabled,
                set_by: set_by(origins.lookups_enabled),
            },
            services: services(lookups, musicbrainz, discogs, artists, origins),
            search_by_names: cfg!(feature = "itunes").then(|| Setting {
                value: lookups.itunes_names,
                set_by: set_by(origins.lookups_itunes_names),
            }),
        }
    }

    fn service(&self, key: &str) -> Option<&LookupService> {
        self.services.iter().find(|service| service.key == key)
    }

    /// Whether this build has a service of this key, switched on or not.
    pub(crate) fn has_service(&self, key: &str) -> bool {
        self.service(key).is_some()
    }

    /// The name of a service, or its key where this build does not have it.
    pub(super) fn name_of<'a>(&'a self, key: &'a str) -> &'a str {
        self.service(key).map_or(key, |service| &service.name)
    }

    /// Whether a service is asked with a credential.
    pub(crate) fn takes_token(&self, key: &str) -> bool {
        self.service(key).is_some_and(|of| of.token.is_some())
    }

    /// Whether a service is not asked only because there is no token for it that can
    /// be used.
    pub(crate) fn lacks_token(&self, key: &str) -> bool {
        let is_on = |of: &&LookupService| self.enabled.value && of.on.value;
        let token = self
            .service(key)
            .filter(is_on)
            .and_then(|of| of.token.as_ref());
        matches!(token, Some(LookupToken::None | LookupToken::Unusable))
    }
}

/// A service that nobody has set the address of, and that takes no token.
#[cfg(any(feature = "musicbrainz", feature = "itunes"))]
fn service(
    (key, name, pace): (&str, &str, std::time::Duration),
    url: &str,
    on: Setting<bool>,
) -> LookupService {
    LookupService {
        key: key.to_owned(),
        name: name.to_owned(),
        on,
        token: None,
        pace_ms: u64::try_from(pace.as_millis()).unwrap_or(u64::MAX),
        url: ritornel_contract::OptionalSetting {
            value: Some(url.to_owned()),
            set_by: set_by(None),
        },
        resting: None,
    }
}

/// The services of this build, in the order they are asked.
#[cfg(any(feature = "musicbrainz", feature = "itunes"))]
fn services(
    lookups: Lookups,
    musicbrainz: &MusicBrainzServer,
    discogs: &DiscogsRun,
    artists: &ArtistKeys,
    origins: &Origins,
) -> Vec<LookupService> {
    #[cfg(feature = "itunes")]
    use ritornel_itunes::ITunes;
    #[cfg(feature = "musicbrainz")]
    use ritornel_musicbrainz::CoverArtArchive;

    #[cfg(not(feature = "musicbrainz"))]
    let _ = musicbrainz;
    #[cfg(not(all(feature = "musicbrainz", feature = "discogs")))]
    let _ = discogs;
    #[cfg(not(feature = "artist-pictures"))]
    let _ = artists;
    let on = |value, origin| Setting {
        value,
        set_by: set_by(origin),
    };
    let described = |of: &ritornel_source::Description| (of.key, of.name, of.pace);
    vec![
        #[cfg(feature = "musicbrainz")]
        LookupService {
            url: ritornel_contract::OptionalSetting {
                value: Some(musicbrainz.url().to_owned()),
                set_by: set_by(origins.musicbrainz_url),
            },
            ..service(
                (
                    ritornel_musicbrainz::KEY,
                    ritornel_musicbrainz::NAME,
                    musicbrainz.pace(),
                ),
                "",
                on(lookups.musicbrainz, origins.lookups_musicbrainz),
            )
        },
        #[cfg(feature = "musicbrainz")]
        service(
            described(CoverArtArchive::DESCRIPTION),
            CoverArtArchive::BASE_URL,
            on(lookups.coverartarchive, origins.lookups_coverartarchive),
        ),
        #[cfg(feature = "itunes")]
        service(
            described(ITunes::DESCRIPTION),
            ITunes::BASE_URL,
            on(lookups.itunes, origins.lookups_itunes),
        ),
        #[cfg(feature = "artist-pictures")]
        LookupService {
            token: Some(match (&artists.fanarttv, artists.fanarttv_is_unusable) {
                (Some(_), _) => LookupToken::Set,
                (None, true) => LookupToken::Unusable,
                (None, false) => LookupToken::None,
            }),
            ..service(
                described(ritornel_fanarttv::FanartTv::DESCRIPTION),
                ritornel_fanarttv::FanartTv::BASE_URL,
                on(lookups.fanarttv, origins.lookups_fanarttv),
            )
        },
        #[cfg(feature = "artist-pictures")]
        LookupService {
            token: Some(match &artists.theaudiodb {
                Some(_) => LookupToken::Set,
                None => LookupToken::Unusable,
            }),
            ..service(
                described(ritornel_theaudiodb::TheAudioDb::DESCRIPTION),
                ritornel_theaudiodb::TheAudioDb::BASE_URL,
                on(lookups.theaudiodb, origins.lookups_theaudiodb),
            )
        },
        #[cfg(feature = "artist-pictures")]
        service(
            described(ritornel_wikimedia::Wikimedia::DESCRIPTION),
            ritornel_wikimedia::Wikimedia::BASE_URL,
            on(lookups.wikimedia, origins.lookups_wikimedia),
        ),
        #[cfg(all(feature = "musicbrainz", feature = "discogs"))]
        LookupService {
            token: Some(discogs.token_state()),
            ..service(
                (
                    ritornel_discogs::KEY,
                    ritornel_discogs::NAME,
                    ritornel_discogs::PACE,
                ),
                ritornel_discogs::BASE_URL,
                on(lookups.discogs, origins.lookups_discogs),
            )
        },
    ]
}

#[cfg(not(any(feature = "musicbrainz", feature = "itunes")))]
fn services(
    _: Lookups,
    _: &MusicBrainzServer,
    _: &DiscogsRun,
    _: &ArtistKeys,
    _: &Origins,
) -> Vec<LookupService> {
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
        let (identification, tally, kinds) = self.library(stores, |library| {
            let identification = self.identification_stage(stores, library)?;
            Ok((
                identification,
                tally(self, library, &keys).map_err(refused)?,
                crate::artwork::tally(self, library).map_err(refused)?,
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
                activity: self.activity(stores, Some(crate::crediting::JOB), is_on, handover)?,
            },
            artwork: Some(ArtworkStage {
                kinds,
                activity: self.activity(
                    stores,
                    None,
                    self.services.artwork.is_some(),
                    &self.artwork().handover,
                )?,
                search_by_names: self.services.lookups.search_by_names.clone(),
            }),
        })
    }

    fn identification_stage(
        &self,
        stores: &Stores,
        library: &LibraryStore,
    ) -> Result<IdentificationStage, RpcError> {
        let online = self.services.online.as_ref();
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
