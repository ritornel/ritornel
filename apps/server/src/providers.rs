//! Built-in providers for one server run. See "Plugin model" in docs/internals/plugins.md.

use std::sync::Arc;

use ritornel_contract::{LookupService, LookupToken, Setting};
use ritornel_engine::identification::Policy;
#[cfg(feature = "musicbrainz")]
use ritornel_musicbrainz::{CoverArtArchive, MusicBrainz};
#[cfg(any(feature = "musicbrainz", feature = "itunes"))]
use ritornel_source::Error;
use ritornel_source::{Catalogue, ExternalId, PictureSource};

#[cfg(any(test, feature = "test-hooks", feature = "musicbrainz"))]
use crate::MusicBrainzServer;
use crate::Run;
use crate::covers::{ArtworkPolicies, ArtworkRun};
#[cfg(all(feature = "musicbrainz", feature = "discogs"))]
use crate::crediting::DiscogsRun;
use crate::dispatch::set_by;
use crate::identifying::Online;

/// What is known of a service without asking it.
pub(crate) struct CreditProvider {
    pub(crate) roles: &'static str,
    pub(crate) key: &'static str,
    pub(crate) name: &'static str,
    /// The address of its page about a release of its own.
    pub(crate) page: fn(&ExternalId) -> Option<String>,
    /// Whether an ID is of a release of its own.
    pub(crate) takes: fn(&ExternalId) -> bool,
}

/// The services, in the order they are asked: the one of recordings, and then
/// those of editions. A build without them asks nobody, and names nobody.
#[cfg(feature = "musicbrainz")]
pub(crate) const CREDIT_SOURCES: &[CreditProvider] = &[
    CreditProvider {
        roles: ritornel_musicbrainz::ROLE_WORDS,
        key: ritornel_musicbrainz::KEY,
        name: ritornel_musicbrainz::NAME,
        page: ritornel_musicbrainz::page,
        takes: ritornel_musicbrainz::takes,
    },
    #[cfg(feature = "discogs")]
    CreditProvider {
        roles: ritornel_discogs::ROLE_WORDS,
        key: ritornel_discogs::KEY,
        name: ritornel_discogs::NAME,
        page: ritornel_discogs::page,
        takes: ritornel_discogs::takes,
    },
];
#[cfg(not(feature = "musicbrainz"))]
pub(crate) const CREDIT_SOURCES: &[CreditProvider] = &[];

/// Live handles are separate from the list shown to operators. A disabled service
/// or one without credentials still has a name, a switch and possibly saved evidence.
#[derive(Debug)]
pub(crate) struct Providers {
    pub(crate) lastfm: Option<crate::lastfm::Lastfm>,
    /// Whether the settings turn MusicBrainz off, so that there is no
    /// catalogue in a build that has one.
    pub(crate) musicbrainz_off: bool,
    pub(crate) catalogue: Option<Arc<dyn Catalogue>>,
    /// What the library's albums are identified by, over the catalogue's own
    /// client where that is the same service. None when online lookups are off
    /// for this run, or it has no service to ask.
    pub(crate) online: Option<Online>,
    /// Stored links can still lead to editions when MusicBrainz is off.
    pub(crate) credits: Option<crate::crediting::CreditServices>,
    /// Who is asked for pictures. None when online lookups are off for this run, or
    /// nobody may be asked.
    pub(crate) artwork: Option<crate::artwork::ArtworkServices>,
    pub(crate) enabled: Setting<bool>,
    pub(crate) lookups: Vec<LookupService>,
    pub(crate) search_by_names: Option<Setting<bool>>,
}

#[cfg(test)]
impl Default for Providers {
    fn default() -> Self {
        let run = Run::default();
        Self::lookups(&run, None, &run.artwork.policies().unwrap())
    }
}

impl Providers {
    pub(crate) fn new(
        run: &mut Run,
        policy: Arc<Policy>,
        policies: &ArtworkPolicies,
        data_dir: &std::path::Path,
    ) -> Self {
        // Test builds only do automatic lookups against an explicit server.
        #[cfg(any(test, feature = "test-hooks"))]
        {
            run.lookups.enabled &= run.musicbrainz != MusicBrainzServer::default();
        }
        #[cfg(feature = "musicbrainz")]
        let source = catalogue(&run.musicbrainz, policy);
        #[cfg(not(feature = "musicbrainz"))]
        let source = {
            let _ = policy;
            None
        };
        let mut providers = Self::lookups(run, source, policies);
        // Last.fm has its own account, permissions and delivery queue.
        let lastfm = std::mem::take(&mut run.lastfm);
        providers.lastfm = Some(crate::lastfm::Lastfm::new(lastfm, data_dir));
        providers
    }

    pub(crate) fn lookups(
        run: &Run,
        source: Option<(Arc<dyn Catalogue>, Online)>,
        policies: &ArtworkPolicies,
    ) -> Self {
        let (catalogue, online) = source.unzip();
        let (switches, origins) = (run.lookups, run.origins);

        let mut providers = Self {
            enabled: setting(switches.enabled, origins.lookups_enabled),
            lookups: Vec::new(),
            search_by_names: cfg!(feature = "itunes")
                .then(|| setting(switches.itunes_names, origins.lookups_itunes_names)),
            musicbrainz_off: !switches.musicbrainz,
            catalogue: catalogue.filter(|_| switches.musicbrainz),
            online: None,
            credits: None,
            artwork: None,
            lastfm: None,
        };

        #[cfg(feature = "musicbrainz")]
        {
            let server = &run.musicbrainz;
            let mut service = service(
                (
                    ritornel_musicbrainz::KEY,
                    ritornel_musicbrainz::NAME,
                    server.pace(),
                ),
                server.url(),
                setting(switches.musicbrainz, origins.lookups_musicbrainz),
            );
            service.url.set_by = set_by(origins.musicbrainz_url);
            providers.lookups.push(service);
        }

        #[cfg(not(any(feature = "musicbrainz", feature = "itunes")))]
        let pictures = Pictures::default();
        #[cfg(any(feature = "musicbrainz", feature = "itunes"))]
        let pictures = Pictures::registered(&mut providers, run);
        #[cfg(all(feature = "musicbrainz", feature = "discogs"))]
        let (pictures, editions) = {
            use ritornel_discogs as discogs;

            let mut pictures = pictures;
            let on = setting(switches.discogs, origins.lookups_discogs);
            providers.lookups.push(LookupService {
                token: Some(run.discogs.token_state()),
                ..service(
                    (discogs::KEY, discogs::NAME, discogs::PACE),
                    discogs::BASE_URL,
                    on,
                )
            });
            let client = run.discogs.client(switches.enabled && switches.discogs);
            if let Some(client) = &client {
                pictures.sources.push(client.clone());
            }
            (
                pictures,
                client.map(|of| of as Arc<dyn ritornel_source::CreditSource>),
            )
        };
        #[cfg(feature = "musicbrainz")]
        if let Some(reader) = online.as_ref().filter(|_| switches.enabled) {
            #[cfg(not(feature = "discogs"))]
            let editions = None;
            // Even with MusicBrainz off its stored releases can lead to Discogs.
            let keys = CREDIT_SOURCES.iter().map(|of| of.key);
            let off = keys.filter(|key| providers.service(key).is_some_and(|of| !of.on.value));
            let sources = [Arc::clone(&reader.releases)].into_iter().chain(editions);
            providers.credits = Some(crate::crediting::CreditServices::new(
                sources.collect(),
                off.collect(),
                Arc::clone(&reader.policy),
            ));
        }
        providers.online = online.filter(|_| switches.enabled && switches.musicbrainz);
        if !pictures.failed && !pictures.sources.is_empty() {
            let links = providers
                .online
                .as_ref()
                .map(|reader| Arc::clone(&reader.subjects));
            providers.artwork = Some(crate::artwork::ArtworkServices::new(
                pictures.sources,
                links,
                policies.clone(),
            ));
        }
        providers
    }

    pub(crate) fn stop(&self) {
        if let Some(catalogue) = &self.catalogue {
            catalogue.stop();
        }
        if let Some(credits) = &self.credits {
            credits.stop();
        }
        if let Some(artwork) = &self.artwork {
            artwork.stop();
        }
    }

    fn service(&self, key: &str) -> Option<&LookupService> {
        self.lookups.iter().find(|service| service.key == key)
    }

    /// Whether this build has a service of this key, switched on or not.
    pub(crate) fn has_service(&self, key: &str) -> bool {
        self.service(key).is_some()
    }

    /// The name of a service, or its key where this build does not have it.
    pub(crate) fn name_of<'a>(&'a self, key: &'a str) -> &'a str {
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

/// The catalogue this build asks, and what it identifies albums by:
/// MusicBrainz, when it is built in, for both.
#[cfg(feature = "musicbrainz")]
pub(crate) fn catalogue(
    server: &MusicBrainzServer,
    policy: Arc<Policy>,
) -> Option<(Arc<dyn Catalogue>, Online)> {
    match MusicBrainz::new(server) {
        Ok(musicbrainz) => Some(services_over(musicbrainz, policy)),
        Err(error) => {
            tracing::warn!(%error, "MusicBrainz cannot be asked");
            None
        }
    }
}

/// The two services that ask through this client: the catalogue for what a listener
/// looks up, and what identifies albums and says what artists link to. This is the one
/// place that makes them, so that its pace and its rests hold for all that is asked.
#[cfg(feature = "musicbrainz")]
pub(crate) fn services_over(
    musicbrainz: MusicBrainz,
    policy: Arc<Policy>,
) -> (Arc<dyn Catalogue>, Online) {
    let musicbrainz = Arc::new(musicbrainz);
    let online = Online::new(Arc::clone(&musicbrainz), policy);
    (musicbrainz, online)
}

#[cfg(all(feature = "musicbrainz", feature = "discogs"))]
impl DiscogsRun {
    pub(crate) fn token_state(&self) -> LookupToken {
        token(self.token.is_some(), self.token_is_unusable)
    }
}

/// A failed picture constructor disables the whole picture set for this run.
/// Keep listing all services, including those whose clients were skipped.
#[derive(Default)]
struct Pictures {
    sources: Vec<Arc<dyn PictureSource>>,
    failed: bool,
}

#[cfg(any(feature = "musicbrainz", feature = "itunes"))]
impl Pictures {
    fn registered(providers: &mut Providers, run: &Run) -> Self {
        let (switches, origins) = (run.lookups, run.origins);
        let mut pictures = Self::default();
        #[cfg(feature = "musicbrainz")]
        pictures.add(
            providers,
            CoverArtArchive::DESCRIPTION,
            CoverArtArchive::BASE_URL,
            setting(switches.coverartarchive, origins.lookups_coverartarchive),
            None,
            || run.artwork.archive(),
        );
        #[cfg(feature = "itunes")]
        {
            use ritornel_itunes::ITunes;
            pictures.add(
                providers,
                ITunes::DESCRIPTION,
                ITunes::BASE_URL,
                setting(switches.itunes, origins.lookups_itunes),
                None,
                || run.artwork.itunes(switches.itunes_names),
            );
        }
        #[cfg(feature = "artist-pictures")]
        {
            use ritornel_fanarttv::FanartTv;
            use ritornel_theaudiodb::TheAudioDb;
            use ritornel_wikimedia::Wikimedia;
            let keys = &run.artist_keys;
            let fanart = keys.fanarttv.as_ref();
            let audio = keys.theaudiodb.as_ref();
            pictures.add(
                providers,
                FanartTv::DESCRIPTION,
                FanartTv::BASE_URL,
                setting(switches.fanarttv, origins.lookups_fanarttv),
                Some(token(fanart.is_some(), keys.fanarttv_is_unusable)),
                || fanart.map_or(Ok(None), |key| run.artwork.fanarttv(key)),
            );
            pictures.add(
                providers,
                TheAudioDb::DESCRIPTION,
                TheAudioDb::BASE_URL,
                setting(switches.theaudiodb, origins.lookups_theaudiodb),
                Some(token(audio.is_some(), true)),
                || audio.map_or(Ok(None), |key| run.artwork.theaudiodb(key)),
            );
            pictures.add(
                providers,
                Wikimedia::DESCRIPTION,
                Wikimedia::BASE_URL,
                setting(switches.wikimedia, origins.lookups_wikimedia),
                None,
                || run.artwork.wikimedia(),
            );
        }

        pictures
    }

    fn add<T: PictureSource + 'static>(
        &mut self,
        providers: &mut Providers,
        description: &ritornel_source::Description,
        url: &str,
        on: Setting<bool>,
        token: Option<LookupToken>,
        build: impl FnOnce() -> Result<Option<T>, Error>,
    ) {
        let active = providers.enabled.value && on.value;
        let of = (description.key, description.name, description.pace);
        providers.lookups.push(LookupService {
            token,
            ..service(of, url, on)
        });
        if active && !self.failed {
            match build() {
                Ok(Some(source)) => self.sources.push(Arc::new(source)),
                Ok(None) => (),
                Err(error) => {
                    tracing::warn!(%error, "nobody can be asked for pictures");
                    self.failed = true;
                }
            }
        }
    }
}

#[cfg(any(
    feature = "artist-pictures",
    all(feature = "musicbrainz", feature = "discogs")
))]
fn token(present: bool, unusable: bool) -> LookupToken {
    match (present, unusable) {
        (true, _) => LookupToken::Set,
        (false, true) => LookupToken::Unusable,
        (false, false) => LookupToken::None,
    }
}

#[cfg(all(feature = "discogs", feature = "musicbrainz"))]
impl DiscogsRun {
    fn client(&self, enabled: bool) -> Option<Arc<ritornel_discogs::Discogs>> {
        let token = self.token.as_ref().filter(|_| enabled)?;
        #[cfg(any(test, feature = "test-hooks"))]
        let url = self.base_url.as_deref();
        #[cfg(not(any(test, feature = "test-hooks")))]
        let url = None;
        ritornel_discogs::Discogs::new(token, url)
            .inspect_err(|error| tracing::warn!(%error, "Discogs cannot be asked"))
            .ok()
            .map(Arc::new)
    }
}

fn setting(value: bool, origin: Option<crate::Origin>) -> Setting<bool> {
    Setting {
        value,
        set_by: set_by(origin),
    }
}

/// Default service details before any credential or address override.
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

impl ArtworkRun {
    #[cfg(feature = "musicbrainz")]
    fn archive(&self) -> Result<Option<ritornel_musicbrainz::CoverArtArchive>, Error> {
        #[cfg(any(test, feature = "test-hooks"))]
        return self
            .coverartarchive_url
            .as_deref()
            .map(ritornel_musicbrainz::CoverArtArchive::on_loopback)
            .transpose();
        #[cfg(not(any(test, feature = "test-hooks")))]
        ritornel_musicbrainz::CoverArtArchive::new().map(Some)
    }

    #[cfg(feature = "itunes")]
    fn itunes(&self, by_names: bool) -> Result<Option<ritornel_itunes::ITunes>, Error> {
        #[cfg(any(test, feature = "test-hooks"))]
        return self
            .itunes_url
            .as_deref()
            .map(|url| ritornel_itunes::ITunes::on_loopback(url, by_names))
            .transpose();
        #[cfg(not(any(test, feature = "test-hooks")))]
        ritornel_itunes::ITunes::new(by_names).map(Some)
    }

    #[cfg(feature = "artist-pictures")]
    fn fanarttv(
        &self,
        key: &ritornel_fanarttv::Key,
    ) -> Result<Option<ritornel_fanarttv::FanartTv>, Error> {
        #[cfg(any(test, feature = "test-hooks"))]
        return self
            .fanarttv_url
            .as_deref()
            .map(|url| ritornel_fanarttv::FanartTv::on_loopback(url, key))
            .transpose();
        #[cfg(not(any(test, feature = "test-hooks")))]
        ritornel_fanarttv::FanartTv::new(key).map(Some)
    }

    #[cfg(feature = "artist-pictures")]
    fn theaudiodb(
        &self,
        key: &ritornel_theaudiodb::Key,
    ) -> Result<Option<ritornel_theaudiodb::TheAudioDb>, Error> {
        #[cfg(any(test, feature = "test-hooks"))]
        return self
            .theaudiodb_url
            .as_deref()
            .map(|url| ritornel_theaudiodb::TheAudioDb::on_loopback(url, key))
            .transpose();
        #[cfg(not(any(test, feature = "test-hooks")))]
        ritornel_theaudiodb::TheAudioDb::new(key).map(Some)
    }

    #[cfg(feature = "artist-pictures")]
    fn wikimedia(&self) -> Result<Option<ritornel_wikimedia::Wikimedia>, Error> {
        #[cfg(any(test, feature = "test-hooks"))]
        return self
            .wikimedia_url
            .as_deref()
            .map(ritornel_wikimedia::Wikimedia::on_loopback)
            .transpose();
        #[cfg(not(any(test, feature = "test-hooks")))]
        ritornel_wikimedia::Wikimedia::new().map(Some)
    }
}
