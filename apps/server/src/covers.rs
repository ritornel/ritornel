//! Who may be asked for pictures of albums. See "Pictures" in
//! docs/internals/plugins.md.

use std::sync::Arc;

use ritornel_source::{Error, PictureSource};

use crate::Lookups;

/// The services that the settings allow, in the order they are asked. `discogs`
/// is the one that credits are fetched through, as both keep to one limit.
/// Nothing is sent.
pub fn cover_sources(
    lookups: Lookups,
    discogs: Option<Arc<dyn PictureSource>>,
) -> Result<Vec<Arc<dyn PictureSource>>, Error> {
    let mut sources: Vec<Arc<dyn PictureSource>> = Vec::new();
    if !lookups.enabled {
        return Ok(sources);
    }
    #[cfg(feature = "musicbrainz")]
    if lookups.coverartarchive {
        sources.push(Arc::new(ritornel_musicbrainz::CoverArtArchive::new()?));
    }
    #[cfg(feature = "itunes")]
    if lookups.itunes {
        sources.push(Arc::new(ritornel_itunes::ITunes::new(
            lookups.itunes_names,
        )?));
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
        cover_sources(lookups, Some(Arc::new(discogs))).unwrap()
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
