//! Who may be asked for pictures of albums. See "Pictures" in
//! docs/internals/plugins.md.

use std::sync::Arc;

use ritornel_engine::artwork::ArtworkPolicy;
use ritornel_source::{Error, PictureSource};

use crate::{ConfigError, Lookups};

/// How this run looks for pictures.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ArtworkRun {
    /// What the settings change of the shipped policy: `[artwork.policy]` in
    /// `config.toml`.
    pub policy: toml::Table,
    /// For tests: the loopback address that stands for the Cover Art Archive.
    /// Without one, a build with the test hooks does not ask it.
    #[cfg(any(test, feature = "test-hooks"))]
    pub coverartarchive_url: Option<String>,
    /// The same for iTunes.
    #[cfg(any(test, feature = "test-hooks"))]
    pub itunes_url: Option<String>,
}

impl ArtworkRun {
    /// The one that a server has with these changes to the policy.
    pub(crate) fn new(policy: toml::Table) -> Self {
        Self {
            policy,
            #[cfg(any(test, feature = "test-hooks"))]
            coverartarchive_url: None,
            #[cfg(any(test, feature = "test-hooks"))]
            itunes_url: None,
        }
    }

    /// The policy in force.
    pub(crate) fn policy(&self) -> Result<ArtworkPolicy, ConfigError> {
        ArtworkPolicy::effective(&self.policy)
            .map_err(|error| ConfigError::Policy("artwork.policy", error))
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
}

/// The services that the settings allow, in the order they are asked. `discogs`
/// is the one that credits are fetched through, as both keep to one limit.
/// Nothing is sent.
pub(crate) fn cover_sources(
    lookups: Lookups,
    run: &ArtworkRun,
    discogs: Option<Arc<dyn PictureSource>>,
) -> Result<Vec<Arc<dyn PictureSource>>, Error> {
    let mut sources: Vec<Arc<dyn PictureSource>> = Vec::new();
    if !lookups.enabled {
        return Ok(sources);
    }
    #[cfg(not(any(feature = "musicbrainz", feature = "itunes")))]
    let _ = run;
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
    sources.extend(discogs.filter(|_| lookups.discogs));
    Ok(sources)
}

#[cfg(all(test, feature = "musicbrainz", feature = "itunes", feature = "discogs"))]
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
            itunes_url: nowhere,
            ..ArtworkRun::default()
        };
        cover_sources(lookups, &run, Some(Arc::new(discogs))).unwrap()
    }

    #[test]
    fn each_service_has_a_switch() {
        assert_eq!(allowed(|_| ()), ["coverartarchive", "itunes", "discogs"]);
        assert_eq!(allowed(|of| of.enabled = false), [""; 0]);
        assert_eq!(
            allowed(|of| of.coverartarchive = false),
            ["itunes", "discogs"]
        );
        assert_eq!(
            allowed(|of| of.itunes = false),
            ["coverartarchive", "discogs"]
        );
        assert_eq!(
            allowed(|of| of.discogs = false),
            ["coverartarchive", "itunes"]
        );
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
