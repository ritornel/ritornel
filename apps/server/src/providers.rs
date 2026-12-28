//! The providers that the hub asks: which there are, how each is set, and the clients
//! that ask them. See "Plugin model" and "The registry" in docs/internals/plugins.md.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

#[cfg(any(
    feature = "artist-pictures",
    all(feature = "musicbrainz", feature = "discogs")
))]
use ritornel_contract::ProviderCredential;
use ritornel_contract::{
    CoverageState, CredentialState, Provider, ProviderCapability, SetBy, Setting,
};
#[cfg(any(test, feature = "musicbrainz", feature = "itunes", feature = "lastfm"))]
use ritornel_contract::{OptionalSetting, ProviderOptions};
use ritornel_engine::identification::Policy;
use ritornel_engine::provider_state::ProviderSettings;
#[cfg(feature = "musicbrainz")]
use ritornel_musicbrainz::{CoverArtArchive, MusicBrainz};
#[cfg(any(feature = "musicbrainz", feature = "itunes"))]
use ritornel_source::Error;
#[cfg(any(feature = "musicbrainz", feature = "itunes"))]
use ritornel_source::client::Gate;
use ritornel_source::{Catalogue, ExternalId, PictureSource};
use tokio::sync::watch;

#[cfg(any(test, feature = "musicbrainz", feature = "test-hooks"))]
use crate::MusicBrainzServer;
use crate::Run;
use crate::covers::{ArtworkPolicies, ArtworkRun};
#[cfg(all(feature = "musicbrainz", feature = "discogs"))]
use crate::crediting::DiscogsRun;
use crate::dispatch::{lock, set_by};
use crate::identifying::Online;

/// What is known of a service without asking it.
pub(crate) struct CreditSourceInfo {
    /// The source's vocabulary for printed credit roles.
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
pub(crate) const CREDIT_SOURCES: &[CreditSourceInfo] = &[
    CreditSourceInfo {
        roles: ritornel_musicbrainz::ROLE_WORDS,
        key: ritornel_musicbrainz::KEY,
        name: ritornel_musicbrainz::NAME,
        page: ritornel_musicbrainz::page,
        takes: ritornel_musicbrainz::takes,
    },
    #[cfg(feature = "discogs")]
    CreditSourceInfo {
        roles: ritornel_discogs::ROLE_WORDS,
        key: ritornel_discogs::KEY,
        name: ritornel_discogs::NAME,
        page: ritornel_discogs::page,
        takes: ritornel_discogs::takes,
    },
];
#[cfg(not(feature = "musicbrainz"))]
pub(crate) const CREDIT_SOURCES: &[CreditSourceInfo] = &[];

/// The providers as they are set now. It is never changed: [`Registry`] has another in
/// its place once anything is set otherwise.
#[derive(Debug)]
pub(crate) struct Providers {
    pub(crate) lastfm: Option<crate::lastfm::Lastfm>,
    /// Who answers a listener's own questions. None while MusicBrainz is not to be asked.
    pub(crate) catalogue: Option<Arc<dyn Catalogue>>,
    /// What the library's albums are identified by, over the catalogue's own
    /// client where that is the same service. None when nobody is asked, or it has no
    /// service to ask.
    pub(crate) online: Option<Online>,
    /// Stored links can still lead to editions when MusicBrainz is off.
    pub(crate) credits: Option<crate::crediting::CreditServices>,
    /// The same client that looks up credits and covers, while Discogs is on.
    #[cfg(feature = "discs")]
    pub(crate) discogs_details: Option<Arc<dyn ritornel_source::ReleaseDetailsSource>>,
    /// Who is asked for pictures. None when nobody is asked, or nobody may be.
    pub(crate) artwork: Option<crate::artwork::ArtworkServices>,
    /// Whether any of them is asked.
    pub(crate) enabled: Setting<bool>,
    /// What an operator is shown of each but Last.fm, in the order they are asked, without
    /// what only a running hub knows. One that is off or has no credential is among them.
    pub(crate) inventory: Vec<Provider>,
    /// What they were made of, to make them again. None in a test that made them by hand.
    pub(crate) setup: Option<Setup>,
}

#[cfg(test)]
impl Default for Providers {
    fn default() -> Self {
        Self::answered_by(None)
    }
}

impl Providers {
    /// Those of a run, with what calls have set. The credentials that calls set are in
    /// `data_dir`.
    pub(crate) fn new(
        run: &Run,
        policy: Arc<Policy>,
        policies: &ArtworkPolicies,
        stored: ProviderSettings,
        data_dir: PathBuf,
    ) -> Self {
        // Test builds only do automatic lookups against an explicit server.
        #[cfg(any(test, feature = "test-hooks"))]
        let may_ask = run.musicbrainz != MusicBrainzServer::default();
        #[cfg(not(any(test, feature = "test-hooks")))]
        let may_ask = true;
        #[cfg(feature = "musicbrainz")]
        let source = catalogue(&run.musicbrainz, policy);
        #[cfg(not(feature = "musicbrainz"))]
        let source = {
            let _ = policy;
            None
        };
        let setup = Setup {
            may_ask,
            stored,
            data_dir: Some(data_dir),
            ..Setup::of(run, source, policies)
        };
        setup.assemble()
    }

    /// Last.fm has its own account, permissions and delivery queue.
    pub(crate) fn with_lastfm(mut self, run: crate::LastfmRun, data_dir: &std::path::Path) -> Self {
        self.lastfm = Some(crate::lastfm::Lastfm::new(run, data_dir));
        self
    }

    #[cfg(all(test, any(feature = "musicbrainz", feature = "itunes")))]
    pub(crate) fn of(
        run: &Run,
        enabled: bool,
        source: Option<(Arc<dyn Catalogue>, Online)>,
        policies: &ArtworkPolicies,
    ) -> Self {
        let mut setup = Setup::of(run, source, policies);
        setup.lookups.enabled = enabled;
        setup.assemble()
    }

    /// The same, where calls can set credentials too.
    #[cfg(all(test, feature = "artist-pictures"))]
    pub(crate) fn keeping_credentials_in(mut self, data_dir: PathBuf) -> Self {
        self.setup.as_mut().unwrap().data_dir = Some(data_dir);
        self
    }

    /// Those of a hub that only this answers for.
    #[cfg(test)]
    pub(crate) fn answered_by(catalogue: Option<Arc<dyn Catalogue>>) -> Self {
        let run = Run::default();
        let mut setup = Setup::of(&run, None, &run.artwork.policies().unwrap());
        setup.lookups.enabled = true;
        setup.catalogue = catalogue;
        setup.assemble()
    }

    /// Nobody at all.
    fn nobody() -> Self {
        Self {
            lastfm: None,
            catalogue: None,
            online: None,
            credits: None,
            #[cfg(feature = "discs")]
            discogs_details: None,
            artwork: None,
            enabled: setting(false, None),
            inventory: Vec::new(),
            setup: None,
        }
    }

    fn provider(&self, key: &str) -> Option<&Provider> {
        self.inventory.iter().find(|provider| provider.key == key)
    }

    /// Whether this build has a provider of this key, switched on or not.
    pub(crate) fn has(&self, key: &str) -> bool {
        self.provider(key).is_some()
    }

    /// Whether the settings let a provider be asked.
    pub(crate) fn is_on(&self, key: &str) -> bool {
        self.enabled.value && self.provider(key).is_some_and(|of| of.on.value)
    }

    /// The name of a provider, or its key where this build does not have it.
    pub(crate) fn name_of<'a>(&'a self, key: &'a str) -> &'a str {
        self.provider(key).map_or(key, |provider| &provider.name)
    }

    /// Whether a provider is asked with a credential.
    pub(crate) fn takes_token(&self, key: &str) -> bool {
        self.provider(key).is_some_and(|of| of.credential.is_some())
    }

    /// Whether a provider is not asked only because there is no credential for it that can
    /// be used.
    pub(crate) fn lacks_token(&self, key: &str) -> bool {
        let credential = self.provider(key).and_then(|of| of.credential.as_ref());
        let state = credential.map(|of| &of.state);
        let is_lacking = matches!(
            state,
            Some(CredentialState::None | CredentialState::Unusable)
        );
        is_lacking && self.is_on(key)
    }

    /// Why a provider cannot be asked before a listener sets it otherwise, if so. Those in
    /// `denied` refused their credential. A pause is no reason, as it is to end.
    pub(crate) fn why_not(&self, key: &str, denied: &BTreeSet<&str>) -> Option<CoverageState> {
        if !self.is_on(key) {
            Some(CoverageState::Off)
        } else if denied.contains(key) {
            Some(CoverageState::CredentialRefused)
        } else if self.lacks_token(key) {
            Some(CoverageState::NoCredential)
        } else {
            None
        }
    }

    /// The same of all that have something, where none of them can be asked: what a listener
    /// can mend by a credential is said before that others are off.
    pub(crate) fn why_nobody(
        &self,
        has: &ProviderCapability,
        denied: &BTreeSet<&str>,
    ) -> Option<CoverageState> {
        let of = self.inventory.iter();
        let of = of.filter(|of| of.capabilities.contains(has));
        let why: Option<Vec<_>> = of.map(|of| self.why_not(&of.key, denied)).collect();
        let why = why?;
        let mendable = [
            CoverageState::CredentialRefused,
            CoverageState::NoCredential,
        ];
        let mendable = mendable.into_iter().find(|state| why.contains(state));
        Some(mendable.unwrap_or(CoverageState::Off))
    }

    /// The allowance of each provider that has one, by its key. Whatever is asked of one
    /// shares it, so each is given once.
    #[cfg(any(feature = "musicbrainz", feature = "itunes"))]
    pub(crate) fn gates(&self) -> BTreeMap<&'static str, &Gate> {
        let catalogue = self.catalogue.iter();
        let catalogue = catalogue.map(|of| (of.description().key, of.gate()));
        let credits = self.credits.iter().flat_map(|of| &of.sources);
        let credits = credits.map(|of| (of.description().key, of.gate()));
        let pictures = self.artwork.iter().flat_map(|of| &of.sources);
        let pictures = pictures.map(|of| (of.description().key, of.gate()));
        let all = catalogue.chain(credits).chain(pictures);
        all.filter_map(|(key, gate)| Some((key, gate?))).collect()
    }

    fn stop(&self) {
        if let Some(setup) = &self.setup {
            setup.stop();
        }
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
}

/// Providers that are not in force yet.
pub(crate) struct Prepared {
    pub(crate) providers: Arc<Providers>,
    /// The clients of the credentials that others took the place of.
    retired: Vec<Arc<dyn PictureSource>>,
}

/// The providers of a running hub, which a call may set otherwise at any time.
#[derive(Debug)]
pub(crate) struct Registry {
    now: RwLock<Arc<Providers>>,
    /// Held from the check of a change until it is in force, so that there is one at a
    /// time.
    changing: Mutex<()>,
    /// Tells whoever waits for a provider that they were set otherwise.
    changes: watch::Sender<()>,
    pub(crate) lastfm: Option<crate::lastfm::Lastfm>,
}

impl Registry {
    /// Takes these out of the services that a core is made of.
    pub(crate) fn taking(providers: &mut Providers) -> Self {
        let mut providers = std::mem::replace(providers, Providers::nobody());
        Self {
            lastfm: providers.lastfm.take(),
            now: RwLock::new(Arc::new(providers)),
            changing: Mutex::default(),
            changes: watch::Sender::new(()),
        }
    }

    pub(crate) fn now(&self) -> Arc<Providers> {
        Arc::clone(&self.now.read().unwrap_or_else(PoisonError::into_inner))
    }

    pub(crate) fn change(&self) -> MutexGuard<'_, ()> {
        lock(&self.changing)
    }

    /// Makes the providers as these settings of calls have them. Whoever's credential was
    /// `renewed` is to be asked with the one that is there now, and every other keeps its
    /// client, and so its allowance. Nothing that is in force changes before
    /// [`publish`](Self::publish). `None` where they are never set otherwise, as in a test.
    pub(crate) fn prepare(&self, stored: ProviderSettings, renewed: &[&str]) -> Option<Prepared> {
        let mut setup = self.now().setup.clone()?;
        setup.stored = stored;
        let retired = setup.renew(renewed);
        let providers = Arc::new(setup.assemble());
        Some(Prepared { providers, retired })
    }

    /// Has these in force. What is under way with a credential that was replaced is broken
    /// off.
    pub(crate) fn publish(&self, prepared: Prepared) {
        let Prepared { providers, retired } = prepared;
        *self.now.write().unwrap_or_else(PoisonError::into_inner) = Arc::clone(&providers);
        if let Some(setup) = &providers.setup {
            setup.follow_options(&providers.inventory);
        }
        retired.iter().for_each(|client| client.stop());
        self.changes.send_replace(());
    }

    pub(crate) fn changes(&self) -> watch::Receiver<()> {
        self.changes.subscribe()
    }

    pub(crate) fn stop(&self) {
        self.now().stop();
    }

    /// Where the credential of this provider is kept that a call sets, if it takes one.
    pub(crate) fn token_file(&self, key: &str) -> Option<PathBuf> {
        let place = CREDENTIALS.iter().find(|of| of.provider == key)?;
        let providers = self.now();
        let data_dir = providers.setup.as_ref()?.data_dir.as_ref()?;
        Some(data_dir.join(place.token_file))
    }
}

/// Where the credential of a provider may be.
struct CredentialPlace {
    provider: &'static str,
    /// The environment variable, which goes before all else.
    variable: &'static str,
    /// The file of the listener's own, which goes before the one of a call.
    #[cfg(any(
        feature = "artist-pictures",
        all(feature = "musicbrainz", feature = "discogs")
    ))]
    own_file: Option<&'static str>,
    /// The file that a call keeps it in. A listener may put one there too.
    token_file: &'static str,
}

const CREDENTIALS: &[CredentialPlace] = &[
    #[cfg(all(feature = "musicbrainz", feature = "discogs"))]
    CredentialPlace {
        provider: ritornel_discogs::KEY,
        variable: ritornel_discogs::TOKEN_VARIABLE,
        own_file: None,
        token_file: ritornel_discogs::TOKEN_FILE,
    },
    #[cfg(feature = "artist-pictures")]
    CredentialPlace {
        provider: ritornel_fanarttv::FanartTv::DESCRIPTION.key,
        variable: ritornel_fanarttv::KEY_VARIABLE,
        own_file: Some(ritornel_fanarttv::KEY_FILE),
        token_file: ritornel_fanarttv::TOKEN_FILE,
    },
    #[cfg(feature = "artist-pictures")]
    CredentialPlace {
        provider: ritornel_theaudiodb::TheAudioDb::DESCRIPTION.key,
        variable: ritornel_theaudiodb::KEY_VARIABLE,
        own_file: Some(ritornel_theaudiodb::KEY_FILE),
        token_file: ritornel_theaudiodb::TOKEN_FILE,
    },
];

/// Whether this can be the credential of a provider: it goes into a header or an address.
pub(crate) fn is_credential(key: &str, text: &str) -> bool {
    #[cfg(feature = "artist-pictures")]
    if key == ritornel_theaudiodb::TheAudioDb::DESCRIPTION.key
        && ritornel_theaudiodb::Key::new(text).is_err()
    {
        return false;
    }
    let _ = key;
    (1..=MOST_CREDENTIAL).contains(&text.len()) && text.bytes().all(|of| of.is_ascii_graphic())
}

/// The most bytes that a credential may have, which is no more than its file may hold.
const MOST_CREDENTIAL: usize = 512;

/// The environment variables that hold a credential, as they were when the server
/// started. `Debug` shows none.
#[derive(Clone, Default)]
pub struct CredentialVariables(BTreeMap<String, String>);

impl CredentialVariables {
    pub(crate) fn read(env: crate::Env<'_>) -> Self {
        let own = CREDENTIALS.iter().map(|of| of.variable);
        #[cfg(feature = "artist-pictures")]
        let own = own.chain([ritornel_fanarttv::CLIENT_KEY_VARIABLE]);
        let set = own.filter_map(|name| {
            let value = env(name)?.into_string().ok()?;
            Some((name.to_owned(), value))
        });
        Self(set.collect())
    }

    #[cfg(any(
        feature = "artist-pictures",
        all(feature = "musicbrainz", feature = "discogs")
    ))]
    fn get(&self, name: &str) -> Option<String> {
        self.0.get(name).cloned()
    }

    /// Whether this one is set to anything.
    #[cfg(any(
        feature = "artist-pictures",
        all(feature = "musicbrainz", feature = "discogs")
    ))]
    fn has(&self, name: &str) -> bool {
        self.0
            .get(name)
            .is_some_and(|value| !value.trim().is_empty())
    }
}

impl std::fmt::Debug for CredentialVariables {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

/// All that the providers are made of: the settings that the server started with, what
/// calls set since, and the clients there are.
#[derive(Debug, Clone)]
pub(crate) struct Setup {
    /// Whether this build asks anybody by itself.
    may_ask: bool,
    lookups: crate::Lookups,
    origins: crate::Origins,
    stored: ProviderSettings,
    #[cfg(any(
        feature = "artist-pictures",
        all(feature = "musicbrainz", feature = "discogs")
    ))]
    variables: CredentialVariables,
    data_dir: Option<PathBuf>,
    #[cfg(feature = "musicbrainz")]
    musicbrainz: MusicBrainzServer,
    #[cfg(feature = "discogs")]
    discogs: crate::DiscogsRun,
    #[cfg(feature = "artist-pictures")]
    artist_keys: crate::ArtistKeys,
    #[cfg(any(feature = "musicbrainz", feature = "itunes"))]
    artwork: ArtworkRun,
    /// Who answers what a listener looks up, and what identifies albums, over one client.
    catalogue: Option<Arc<dyn Catalogue>>,
    online: Option<Online>,
    policies: ArtworkPolicies,
    clients: Clients,
}

/// The clients that were made so far, also of a provider that was switched off since. So
/// one that is switched on again has the allowance that it had.
#[derive(Debug, Clone, Default)]
struct Clients {
    #[cfg(feature = "musicbrainz")]
    coverartarchive: Option<Arc<CoverArtArchive>>,
    #[cfg(feature = "itunes")]
    itunes: Option<Arc<ritornel_itunes::ITunes>>,
    #[cfg(feature = "artist-pictures")]
    fanarttv: Option<Arc<ritornel_fanarttv::FanartTv>>,
    #[cfg(feature = "artist-pictures")]
    theaudiodb: Option<Arc<ritornel_theaudiodb::TheAudioDb>>,
    #[cfg(feature = "artist-pictures")]
    wikimedia: Option<Arc<ritornel_wikimedia::Wikimedia>>,
    #[cfg(all(feature = "musicbrainz", feature = "discogs"))]
    discogs: Option<Arc<ritornel_discogs::Discogs>>,
}

/// Lets go of this client, so that another is made.
#[cfg(any(feature = "musicbrainz", feature = "itunes"))]
fn retire<T: PictureSource + 'static>(
    client: &mut Option<Arc<T>>,
) -> Option<Arc<dyn PictureSource>> {
    client.take().map(|client| client as Arc<dyn PictureSource>)
}

impl Clients {
    fn stop(mut self) {
        let all: Vec<Option<Arc<dyn PictureSource>>> = vec![
            #[cfg(feature = "musicbrainz")]
            retire(&mut self.coverartarchive),
            #[cfg(feature = "itunes")]
            retire(&mut self.itunes),
            #[cfg(feature = "artist-pictures")]
            retire(&mut self.fanarttv),
            #[cfg(feature = "artist-pictures")]
            retire(&mut self.theaudiodb),
            #[cfg(feature = "artist-pictures")]
            retire(&mut self.wikimedia),
            #[cfg(all(feature = "musicbrainz", feature = "discogs"))]
            retire(&mut self.discogs),
        ];
        let _ = &mut self;
        all.iter().flatten().for_each(|client| client.stop());
    }
}

impl Setup {
    fn of(
        run: &Run,
        source: Option<(Arc<dyn Catalogue>, Online)>,
        policies: &ArtworkPolicies,
    ) -> Self {
        let (catalogue, online) = source.unzip();
        Self {
            may_ask: true,
            lookups: run.lookups,
            origins: run.origins,
            stored: ProviderSettings::default(),
            #[cfg(any(
                feature = "artist-pictures",
                all(feature = "musicbrainz", feature = "discogs")
            ))]
            variables: run.credential_variables.clone(),
            data_dir: None,
            #[cfg(feature = "musicbrainz")]
            musicbrainz: run.musicbrainz.clone(),
            #[cfg(feature = "discogs")]
            discogs: run.discogs.clone(),
            #[cfg(feature = "artist-pictures")]
            artist_keys: run.artist_keys.clone(),
            #[cfg(any(feature = "musicbrainz", feature = "itunes"))]
            artwork: run.artwork.clone(),
            catalogue,
            online,
            policies: policies.clone(),
            clients: Clients::default(),
        }
    }

    fn stop(&self) {
        self.clients.clone().stop();
    }

    /// Reads the credentials of these providers again. Gives the clients that are to be
    /// stopped once others are in their place.
    fn renew(&mut self, providers: &[&str]) -> Vec<Arc<dyn PictureSource>> {
        let mut retired: Vec<Option<Arc<dyn PictureSource>>> = Vec::new();
        let Some(data_dir) = &self.data_dir else {
            return Vec::new();
        };
        let _ = (data_dir, providers);
        #[cfg(all(feature = "musicbrainz", feature = "discogs"))]
        if providers.contains(&ritornel_discogs::KEY) {
            self.discogs = self
                .discogs
                .found(|name| self.variables.get(name), data_dir);
            retired.push(retire(&mut self.clients.discogs));
        }
        #[cfg(feature = "artist-pictures")]
        {
            let has = |key| providers.contains(&key);
            let fanarttv = has(ritornel_fanarttv::FanartTv::DESCRIPTION.key);
            let theaudiodb = has(ritornel_theaudiodb::TheAudioDb::DESCRIPTION.key);
            if fanarttv || theaudiodb {
                let get = |name: &str| self.variables.get(name);
                self.artist_keys = crate::ArtistKeys::find(get, data_dir);
            }
            if fanarttv {
                retired.push(retire(&mut self.clients.fanarttv));
            }
            if theaudiodb {
                retired.push(retire(&mut self.clients.theaudiodb));
            }
        }
        retired.drain(..).flatten().collect()
    }

    /// Has the clients that were kept go by the options that are in force now.
    fn follow_options(&self, inventory: &[Provider]) {
        let _ = inventory;
        #[cfg(feature = "itunes")]
        if let Some(itunes) = &self.clients.itunes {
            let key = ritornel_itunes::ITunes::DESCRIPTION.key;
            let of = inventory.iter().find(|of| of.key == key);
            if let Some(by_names) = of.and_then(|of| of.options.search_by_names.as_ref()) {
                itunes.search_by_names(by_names.value);
            }
        }
    }

    /// What gave a provider its credential.
    #[cfg(any(
        feature = "artist-pictures",
        all(feature = "musicbrainz", feature = "discogs")
    ))]
    fn credential_set_by(&self, key: &str) -> SetBy {
        let Some(place) = CREDENTIALS.iter().find(|of| of.provider == key) else {
            return SetBy::Default;
        };
        if self.variables.has(place.variable) {
            return SetBy::Environment;
        }
        // One that is there and cannot be used is in the way all the same.
        let holds = |file: &str| {
            let dir = self.data_dir.as_ref()?;
            let found = ritornel_source::secret::Secret::find("", file, |_| None, dir);
            (!matches!(found, Ok(None))).then_some(())
        };
        if place.own_file.and_then(holds).is_some() {
            SetBy::File
        } else if holds(place.token_file).is_some() {
            SetBy::Call
        } else {
            SetBy::Default
        }
    }

    /// The switch of a provider: as the server was started with it, else as a call set it.
    #[cfg(any(test, feature = "musicbrainz", feature = "itunes"))]
    fn switch(&self, key: &str, value: bool, origin: Option<crate::Origin>) -> Setting<bool> {
        let stored = self.stored.providers.get(key).and_then(|of| of.on);
        resolved(value, origin, stored)
    }

    /// Makes the providers. A client that is there already is used again.
    fn assemble(mut self) -> Providers {
        let (switches, origins) = (self.lookups, self.origins);
        let stored = self.stored.enabled;
        let mut enabled = resolved(switches.enabled, origins.lookups_enabled, stored);
        enabled.value &= self.may_ask;
        let registered = Registration::build(&mut self, enabled.value);
        let mut providers = Providers {
            enabled,
            inventory: registered.inventory,
            ..Providers::nobody()
        };
        let enabled = providers.enabled.value;
        // An injected catalogue needs a switch even when the real client is absent.
        #[cfg(all(test, not(feature = "musicbrainz")))]
        if let Some(catalogue) = &self.catalogue {
            let of = catalogue.description();
            let on = self.switch(of.key, switches.musicbrainz, origins.lookups_musicbrainz);
            let can = [ProviderCapability::Identification];
            providers
                .inventory
                .push(described(of, "https://example.invalid", &can, on));
        }
        let is_on = providers.is_on("musicbrainz");
        providers.catalogue = self.catalogue.clone().filter(|_| is_on);
        let online = self.online.clone();

        #[cfg(feature = "musicbrainz")]
        if let Some(reader) = online.as_ref().filter(|_| enabled) {
            // Even with MusicBrainz off its stored releases can lead to Discogs.
            let keys = CREDIT_SOURCES.iter().map(|of| of.key);
            let off = keys.filter(|key| providers.has(key) && !providers.is_on(key));
            let sources = [Arc::clone(&reader.releases)]
                .into_iter()
                .chain(registered.editions);
            providers.credits = Some(crate::crediting::CreditServices::new(
                sources.collect(),
                off.collect(),
                Arc::clone(&reader.policy),
            ));
        }
        providers.online = online.filter(|_| enabled && is_on);
        if !registered.picture_error && !registered.pictures.is_empty() {
            let links = providers
                .online
                .as_ref()
                .map(|reader| Arc::clone(&reader.subjects));
            providers.artwork = Some(crate::artwork::ArtworkServices::new(
                registered.pictures,
                links,
                self.policies.clone(),
            ));
        }
        #[cfg(all(feature = "discs", feature = "discogs", feature = "musicbrainz"))]
        if providers.is_on(ritornel_discogs::KEY)
            && let Some(client) = &self.clients.discogs
        {
            providers.discogs_details = Some(client.clone());
        }
        // A listener can name a Discogs release directly, without MusicBrainz links.
        #[cfg(all(feature = "discs", feature = "discogs", not(feature = "musicbrainz")))]
        if enabled
            && switches.discogs
            && let Some(client) = self.discogs.details_service()
        {
            providers.discogs_details = Some(client);
        }
        providers.setup = Some(self);
        providers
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

/// The inventory and its live handles are assembled together. A failed picture
/// constructor disables the whole picture set but leaves every description visible.
#[derive(Default)]
struct Registration {
    inventory: Vec<Provider>,
    #[cfg(feature = "musicbrainz")]
    editions: Option<Arc<dyn ritornel_source::CreditSource>>,
    pictures: Vec<Arc<dyn PictureSource>>,
    picture_error: bool,
}

impl Registration {
    #[cfg(not(any(feature = "musicbrainz", feature = "itunes")))]
    fn build(_: &mut Setup, _: bool) -> Self {
        Self::default()
    }

    #[cfg(any(feature = "musicbrainz", feature = "itunes"))]
    fn build(setup: &mut Setup, enabled: bool) -> Self {
        use ProviderCapability as Can;

        let (switches, origins) = (setup.lookups, setup.origins);
        let mut clients = std::mem::take(&mut setup.clients);
        let mut registry = Self::default();
        #[cfg(feature = "musicbrainz")]
        {
            use ritornel_musicbrainz::{KEY, NAME};
            let server = &setup.musicbrainz;
            let on = setup.switch(KEY, switches.musicbrainz, origins.lookups_musicbrainz);
            let can = [Can::Identification, Can::Credits];
            let mut provider = provider((KEY, NAME, server.pace()), server.url(), &can, on);
            provider.url.set_by = set_by(origins.musicbrainz_url);
            registry.inventory.push(provider);

            let of = CoverArtArchive::DESCRIPTION;
            let origin = origins.lookups_coverartarchive;
            let on = setup.switch(of.key, switches.coverartarchive, origin);
            let provider = described(of, CoverArtArchive::BASE_URL, &[Can::Covers], on);
            let build = || setup.artwork.archive();
            registry.add(enabled, provider, &mut clients.coverartarchive, build);
        }
        #[cfg(feature = "itunes")]
        {
            use ritornel_itunes::ITunes;
            let of = ITunes::DESCRIPTION;
            let on = setup.switch(of.key, switches.itunes, origins.lookups_itunes);
            let stored = setup.stored.providers.get(of.key);
            let by_names = resolved(
                switches.itunes_names,
                origins.lookups_itunes_names,
                stored.and_then(|of| of.search_by_names),
            );
            let is_by_names = by_names.value;
            let mut provider = described(of, ITunes::BASE_URL, &[Can::Covers], on);
            provider.options.search_by_names = Some(by_names);
            let build = || setup.artwork.itunes(is_by_names);
            registry.add(enabled, provider, &mut clients.itunes, build);
        }
        #[cfg(feature = "artist-pictures")]
        {
            use ritornel_fanarttv::FanartTv;
            use ritornel_theaudiodb::TheAudioDb;
            use ritornel_wikimedia::Wikimedia;
            let keys = &setup.artist_keys;
            let both = [Can::Portraits, Can::Headers];

            let (of, key) = (FanartTv::DESCRIPTION, keys.fanarttv.as_ref());
            let on = setup.switch(of.key, switches.fanarttv, origins.lookups_fanarttv);
            let mut provider = described(of, FanartTv::BASE_URL, &both, on);
            let state = credential(key.is_some(), keys.fanarttv_is_unusable);
            provider.credential = Some(setup.credential(of.key, state));
            let build = || key.map_or(Ok(None), |key| setup.artwork.fanarttv(key));
            registry.add(enabled, provider, &mut clients.fanarttv, build);

            let (of, key) = (TheAudioDb::DESCRIPTION, keys.theaudiodb.as_ref());
            let on = setup.switch(of.key, switches.theaudiodb, origins.lookups_theaudiodb);
            let mut provider = described(of, TheAudioDb::BASE_URL, &both, on);
            let state = credential(key.is_some(), true);
            provider.credential = Some(setup.credential(of.key, state));
            let build = || key.map_or(Ok(None), |key| setup.artwork.theaudiodb(key));
            registry.add(enabled, provider, &mut clients.theaudiodb, build);

            let of = Wikimedia::DESCRIPTION;
            let on = setup.switch(of.key, switches.wikimedia, origins.lookups_wikimedia);
            let provider = described(of, Wikimedia::BASE_URL, &both, on);
            let build = || setup.artwork.wikimedia();
            registry.add(enabled, provider, &mut clients.wikimedia, build);
        }

        #[cfg(all(feature = "musicbrainz", feature = "discogs"))]
        {
            use ritornel_discogs::{BASE_URL, KEY, NAME, PACE};

            let on = setup.switch(KEY, switches.discogs, origins.lookups_discogs);
            let is_asked = enabled && on.value;
            let mut can = vec![Can::Credits, Can::Covers];
            if cfg!(feature = "artist-pictures") {
                can.push(Can::Portraits);
            }
            let state = setup.discogs.credential_state();
            registry.inventory.push(Provider {
                credential: Some(setup.credential(KEY, state)),
                ..provider((KEY, NAME, PACE), BASE_URL, &can, on)
            });
            if is_asked {
                let client = clients
                    .discogs
                    .take()
                    .or_else(|| setup.discogs.details_service());
                if let Some(client) = client {
                    clients.discogs = Some(Arc::clone(&client));
                    registry.pictures.push(client.clone());
                    registry.editions = Some(client);
                }
            }
        }
        setup.clients = clients;
        registry
    }

    /// Lists a provider of pictures, and has it asked if it is switched on. `client` is the
    /// one there is, or is given the one that is made.
    #[cfg(any(feature = "musicbrainz", feature = "itunes"))]
    fn add<T: PictureSource + 'static>(
        &mut self,
        enabled: bool,
        provider: Provider,
        client: &mut Option<Arc<T>>,
        build: impl FnOnce() -> Result<Option<T>, Error>,
    ) {
        let is_asked = enabled && provider.on.value;
        self.inventory.push(provider);
        if !is_asked || self.picture_error {
            return;
        }
        if client.is_none() {
            match build() {
                Ok(built) => *client = built.map(Arc::new),
                Err(error) => {
                    tracing::warn!(%error, "nobody can be asked for pictures");
                    self.picture_error = true;
                }
            }
        }
        if let Some(client) = client {
            self.pictures
                .push(Arc::clone(client) as Arc<dyn PictureSource>);
        }
    }
}

#[cfg(any(
    feature = "artist-pictures",
    all(feature = "musicbrainz", feature = "discogs")
))]
impl Setup {
    fn credential(&self, key: &str, state: CredentialState) -> ProviderCredential {
        ProviderCredential {
            state,
            set_by: self.credential_set_by(key),
        }
    }
}

#[cfg(any(
    feature = "artist-pictures",
    all(feature = "musicbrainz", feature = "discogs")
))]
fn credential(is_there: bool, is_unusable: bool) -> CredentialState {
    match (is_there, is_unusable) {
        (true, _) => CredentialState::Set,
        (false, true) => CredentialState::Unusable,
        (false, false) => CredentialState::None,
    }
}

#[cfg(all(feature = "discogs", feature = "musicbrainz"))]
impl DiscogsRun {
    pub(crate) fn credential_state(&self) -> CredentialState {
        credential(self.token.is_some(), self.token_is_unusable)
    }
}

fn setting(value: bool, origin: Option<crate::Origin>) -> Setting<bool> {
    Setting {
        value,
        set_by: set_by(origin),
    }
}

/// What the server was started with where anything said so, else what a call set, else the
/// default.
fn resolved(value: bool, origin: Option<crate::Origin>, stored: Option<bool>) -> Setting<bool> {
    match stored.filter(|_| origin.is_none()) {
        Some(value) => Setting {
            value,
            set_by: SetBy::Call,
        },
        None => setting(value, origin),
    }
}

#[cfg(any(test, feature = "musicbrainz", feature = "itunes"))]
fn described(
    of: &ritornel_source::Description,
    url: &str,
    can: &[ProviderCapability],
    on: Setting<bool>,
) -> Provider {
    provider((of.key, of.name, of.pace), url, can, on)
}

/// What is known of a provider before anything is asked of it, without a credential.
#[cfg(any(test, feature = "musicbrainz", feature = "itunes", feature = "lastfm"))]
pub(crate) fn provider(
    (key, name, pace): (&str, &str, std::time::Duration),
    url: &str,
    can: &[ProviderCapability],
    on: Setting<bool>,
) -> Provider {
    Provider {
        key: key.to_owned(),
        name: name.to_owned(),
        capabilities: can.to_vec(),
        on,
        credential: None,
        url: OptionalSetting {
            value: Some(url.to_owned()),
            set_by: SetBy::Default,
        },
        pace_ms: u64::try_from(pace.as_millis()).unwrap_or(u64::MAX),
        options: ProviderOptions::default(),
        pause: false,
        waits: Vec::new(),
        active: Vec::new(),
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

#[cfg(all(
    test,
    feature = "artist-pictures",
    feature = "itunes",
    feature = "discogs"
))]
mod tests {
    use std::path::Path;

    use ritornel_source::PictureKey;

    use super::*;
    use crate::{ArtistKeys, Lookups};

    /// The keys of the services that are left once `off` has turned switches off.
    fn allowed(off: impl Fn(&mut Lookups)) -> Vec<&'static str> {
        sources(off).iter().map(|of| of.description().key).collect()
    }

    fn sources(off: impl Fn(&mut Lookups)) -> Vec<Arc<dyn PictureSource>> {
        let run = configured(off);
        let policies = run.artwork.policies().unwrap();
        let mut setup = Setup::of(&run, None, &policies);
        Registration::build(&mut setup, run.lookups.enabled).pictures
    }

    fn configured(off: impl Fn(&mut Lookups)) -> Run {
        let token =
            ritornel_discogs::Token::find(|_| Some("SENTINEL".to_owned()), Path::new("")).unwrap();

        let mut lookups = Lookups {
            enabled: true,
            ..Lookups::default()
        };
        off(&mut lookups);
        // Nothing is sent there.
        let nowhere = Some("http://127.0.0.1:9/".to_owned());
        let run = ArtworkRun {
            coverartarchive_url: nowhere.clone(),
            itunes_url: nowhere.clone(),
            fanarttv_url: nowhere.clone(),
            theaudiodb_url: nowhere.clone(),
            wikimedia_url: nowhere,
            ..ArtworkRun::default()
        };
        let key = |name: &str| (name == "RITORNEL_FANARTTV_KEY").then(|| "SENTINEL".to_owned());
        Run {
            lookups,
            artwork: run,
            artist_keys: ArtistKeys::find(key, Path::new("")),
            discogs: DiscogsRun {
                token: Some(token),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn failed_picture_client_disables_pictures_but_preserves_inventory() {
        let mut run = configured(|_| ());
        let policies = run.artwork.policies().unwrap();
        let valid = Providers::of(&run, true, None, &policies);
        assert!(valid.artwork.is_some());
        run.artwork.itunes_url = Some("not a URL".to_owned());
        let failed = Providers::of(&run, true, None, &policies);
        assert!(failed.artwork.is_none());
        assert_eq!(failed.inventory, valid.inventory);
    }

    #[test]
    fn each_service_has_a_switch() {
        type Switch = fn(&mut Lookups) -> &mut bool;
        let switches: [(&str, Switch); 6] = [
            ("coverartarchive", |of| &mut of.coverartarchive),
            ("itunes", |of| &mut of.itunes),
            ("fanarttv", |of| &mut of.fanarttv),
            ("theaudiodb", |of| &mut of.theaudiodb),
            ("wikimedia", |of| &mut of.wikimedia),
            ("discogs", |of| &mut of.discogs),
        ];
        let all = switches.map(|(key, _)| key);
        assert_eq!(allowed(|_| ()), all);
        assert_eq!(allowed(|of| of.enabled = false), [""; 0]);
        for (off, switch) in switches {
            let left: Vec<_> = all.into_iter().filter(|key| *key != off).collect();
            assert_eq!(allowed(|of| *switch(of) = false), left);
        }
    }

    /// A key that a service does not take is refused before anything is sent.
    #[test]
    fn switch_for_names_leaves_barcodes() {
        let (artist, title) = ("Moss Arcade".to_owned(), "Low Tide".to_owned());
        let names = PictureKey::Names {
            artist: artist.clone(),
            title: title.clone(),
        };
        let barcode = PictureKey::Barcode {
            barcode: "700000000012".to_owned(),
            artist,
            title,
        };
        let taken = |by_names: bool, key| {
            let sources = sources(|of| of.itunes_names = by_names);
            sources.iter().filter(|of| of.takes(key)).count()
        };
        assert_eq!((taken(true, &names), taken(true, &barcode)), (1, 1));
        assert_eq!((taken(false, &names), taken(false, &barcode)), (0, 1));
    }
}
