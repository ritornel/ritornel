//! Who may be asked for pictures of albums and artists. See "Pictures" in
//! docs/internals/plugins.md.

use ritornel_engine::artwork::{ArtworkPolicy, ArtworkRole};
#[cfg(feature = "artist-pictures")]
use ritornel_source::Error;
use serde::Deserialize;

use crate::ConfigError;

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
            let policy = policy.map_err(|error| ConfigError::Policy(name, error))?;
            for rule in policy.dormant() {
                tracing::warn!(
                    setting = name,
                    rule,
                    "this version has no such artwork rule"
                );
            }
            Ok(policy)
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
}
