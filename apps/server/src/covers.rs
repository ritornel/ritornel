//! Who may be asked for pictures of albums and artists. See "Pictures" in
//! docs/internals/plugins.md.

use std::sync::Arc;

use ritornel_engine::artwork::{ArtworkPolicy, ArtworkRole};
use ritornel_source::{Error, PictureSource};
use serde::Deserialize;

use crate::{ConfigError, Lookups};

/// What the settings change of the shipped policies: `[artwork]` in `config.toml`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PolicyChanges {
    /// Of covers: its days, its order, and a table for each source, by what it is asked
    /// by.
    pub policy: toml::Table,
    /// The same for the portraits of artists.
    pub portrait_policy: toml::Table,
    /// And for their headers.
    pub header_policy: toml::Table,
    /// And for the portraits of people that albums credit.
    pub person_policy: toml::Table,
    /// Whether the Cover Art Archive is asked for the cover of an album that has only a
    /// suggested match, by that. It may be the wrong album, so it is off by itself.
    pub suggested_covers: bool,
}

/// How this run looks for pictures.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ArtworkRun {
    /// What the settings change of the shipped policies.
    pub changes: PolicyChanges,
    /// For tests: the loopback address that stands for the Cover Art Archive.
    /// Without one, a build with the test hooks does not ask it.
    #[cfg(any(test, feature = "test-hooks"))]
    pub coverartarchive_url: Option<String>,
    /// The same for iTunes.
    #[cfg(any(test, feature = "test-hooks"))]
    pub itunes_url: Option<String>,
    /// The same for Fanart.tv.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fanarttv_url: Option<String>,
    /// The same for TheAudioDB, with a `/` at its end.
    #[cfg(any(test, feature = "test-hooks"))]
    pub theaudiodb_url: Option<String>,
    /// The same for Wikidata and Wikimedia Commons together.
    #[cfg(any(test, feature = "test-hooks"))]
    pub wikimedia_url: Option<String>,
}

/// The policies in force: which picture comes before which.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ArtworkPolicies {
    pub(crate) cover: ArtworkPolicy,
    pub(crate) portrait: ArtworkPolicy,
    pub(crate) header: ArtworkPolicy,
    pub(crate) person: ArtworkPolicy,
}

impl ArtworkPolicies {
    pub(crate) fn of(&self, role: ArtworkRole) -> &ArtworkPolicy {
        match role {
            ArtworkRole::Cover => &self.cover,
            ArtworkRole::Portrait => &self.portrait,
            ArtworkRole::Header => &self.header,
            ArtworkRole::Person => &self.person,
        }
    }
}

/// The keys that pictures of artists are asked for with, read as the server starts.
#[derive(Debug, Clone, Default)]
pub struct ArtistKeys {
    /// Fanart.tv's. Without one it is not asked.
    #[cfg(feature = "artist-pictures")]
    pub fanarttv: Option<ritornel_fanarttv::Key>,
    /// Whether there is one that cannot be used.
    #[cfg(feature = "artist-pictures")]
    pub fanarttv_is_unusable: bool,
    /// TheAudioDB's, which has one for everybody. There is none only where the
    /// listener gave one that cannot be used.
    #[cfg(feature = "artist-pictures")]
    pub theaudiodb: Option<ritornel_theaudiodb::Key>,
}

#[cfg(feature = "artist-pictures")]
impl ArtistKeys {
    /// Finds them in the environment, in the data directory or in this build. One that
    /// cannot be used is said so in the log.
    pub(crate) fn find(env: impl Fn(&str) -> Option<String>, data_dir: &std::path::Path) -> Self {
        let unusable = |service: &str, error: &Error| {
            tracing::warn!(service, %error, "a service is not asked for pictures of artists");
        };
        let fanarttv = ritornel_fanarttv::Key::find(&env, data_dir);
        let fanarttv = fanarttv.inspect_err(|error| unusable("fanarttv", error));
        let theaudiodb = ritornel_theaudiodb::Key::find(&env, data_dir);
        let theaudiodb = theaudiodb.inspect_err(|error| unusable("theaudiodb", error));
        Self {
            fanarttv_is_unusable: fanarttv.is_err(),
            fanarttv: fanarttv.ok().flatten(),
            theaudiodb: theaudiodb.ok(),
        }
    }
}

impl ArtworkRun {
    /// The one that a server has with these changes to the policies.
    pub(crate) fn new(changes: PolicyChanges) -> Self {
        Self {
            changes,
            #[cfg(any(test, feature = "test-hooks"))]
            coverartarchive_url: None,
            #[cfg(any(test, feature = "test-hooks"))]
            itunes_url: None,
            #[cfg(any(test, feature = "test-hooks"))]
            fanarttv_url: None,
            #[cfg(any(test, feature = "test-hooks"))]
            theaudiodb_url: None,
            #[cfg(any(test, feature = "test-hooks"))]
            wikimedia_url: None,
        }
    }

    /// The policies in force.
    pub(crate) fn policies(&self) -> Result<ArtworkPolicies, ConfigError> {
        let effective = |role, name, overrides| {
            let policy = ArtworkPolicy::effective(role, overrides);
            policy.map_err(|error| ConfigError::Policy(name, error))
        };
        let changes = &self.changes;
        let (portrait, header) = ("artwork.portrait_policy", "artwork.header_policy");
        let person = "artwork.person_policy";
        Ok(ArtworkPolicies {
            cover: effective(ArtworkRole::Cover, "artwork.policy", &changes.policy)?,
            portrait: effective(ArtworkRole::Portrait, portrait, &changes.portrait_policy)?,
            header: effective(ArtworkRole::Header, header, &changes.header_policy)?,
            person: effective(ArtworkRole::Person, person, &changes.person_policy)?,
        })
    }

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

/// The services that the settings allow, in the order they are asked. `discogs`
/// is the one that credits are fetched through, as both keep to one limit.
/// Each says itself what it can be asked by. Nothing is sent.
pub(crate) fn picture_sources(
    lookups: Lookups,
    run: &ArtworkRun,
    keys: &ArtistKeys,
    discogs: Option<Arc<dyn PictureSource>>,
) -> Result<Vec<Arc<dyn PictureSource>>, Error> {
    let mut sources: Vec<Arc<dyn PictureSource>> = Vec::new();
    if !lookups.enabled {
        return Ok(sources);
    }
    #[cfg(not(any(feature = "musicbrainz", feature = "itunes")))]
    let _ = run;
    #[cfg(not(feature = "artist-pictures"))]
    let _ = keys;
    #[cfg(feature = "musicbrainz")]
    if lookups.coverartarchive
        && let Some(archive) = run.archive()?
    {
        sources.push(Arc::new(archive));
    }
    #[cfg(feature = "itunes")]
    if lookups.itunes
        && let Some(itunes) = run.itunes(lookups.itunes_names)?
    {
        sources.push(Arc::new(itunes));
    }
    #[cfg(feature = "artist-pictures")]
    {
        if let Some(key) = keys.fanarttv.as_ref().filter(|_| lookups.fanarttv)
            && let Some(fanarttv) = run.fanarttv(key)?
        {
            sources.push(Arc::new(fanarttv));
        }
        if let Some(key) = keys.theaudiodb.as_ref().filter(|_| lookups.theaudiodb)
            && let Some(theaudiodb) = run.theaudiodb(key)?
        {
            sources.push(Arc::new(theaudiodb));
        }
        if lookups.wikimedia
            && let Some(wikimedia) = run.wikimedia()?
        {
            sources.push(Arc::new(wikimedia));
        }
    }
    sources.extend(discogs.filter(|_| lookups.discogs));
    Ok(sources)
}

#[cfg(all(
    test,
    feature = "artist-pictures",
    feature = "itunes",
    feature = "discogs"
))]
mod tests {
    use std::path::Path;

    use ritornel_discogs::{Discogs, Token};
    use ritornel_source::PictureKey;

    use super::*;

    /// The keys of the services that are left once `off` has turned switches off.
    fn allowed(off: impl Fn(&mut Lookups)) -> Vec<&'static str> {
        sources(off).iter().map(|of| of.description().key).collect()
    }

    fn sources(off: impl Fn(&mut Lookups)) -> Vec<Arc<dyn PictureSource>> {
        let token = Token::find(|_| Some("SENTINEL".to_owned()), Path::new("")).unwrap();
        let discogs = Discogs::new(&token, None).unwrap();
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
        let keys = ArtistKeys::find(key, Path::new(""));
        picture_sources(lookups, &run, &keys, Some(Arc::new(discogs))).unwrap()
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
