//! Cuts what an artist's page shows out of what was downloaded: a square around the
//! face for a portrait, and a band for a header. See "Crops" in
//! docs/internals/artwork.md.

use ritornel_engine::artwork::ArtworkRole;
use ritornel_engine::covers::{CoverError, FetchedPicture};

/// What is shown of a downloaded picture.
#[derive(Debug)]
pub(super) struct Cut {
    pub(super) picture: FetchedPicture,
    /// Whether it is a portrait in which no face was found. One of an artist who is not
    /// known to be a person or a group shows only if a listener picks it.
    pub(super) lacks_face: bool,
}

/// Finds faces. The model is read for the first portrait.
#[derive(Debug, Default)]
pub(crate) struct Cropper {
    #[cfg(feature = "artist-pictures")]
    detector: std::sync::OnceLock<Result<ritornel_crop::Detector, String>>,
}

impl Cropper {
    /// The picture to keep of a downloaded file, or `None` where it is none to use. An
    /// error is no word about the picture. All of it is decoded, so this is for a
    /// thread that may wait.
    pub(super) fn cut(&self, file: Vec<u8>, role: ArtworkRole) -> Result<Option<Cut>, CoverError> {
        if role == ArtworkRole::Cover {
            let whole = FetchedPicture::decode(file)?;
            return Ok(Some(Cut {
                picture: whole,
                lacks_face: false,
            }));
        }
        self.cut_artist(&file, role)
    }

    #[cfg(feature = "artist-pictures")]
    fn cut_artist(&self, file: &[u8], role: ArtworkRole) -> Result<Option<Cut>, CoverError> {
        use ritornel_crop::{CROP_RULE_VERSION, header_crop};

        let failed = |why: String| CoverError::Failed(why);
        // Turned as its EXIF says, and at its full size.
        let original = ritornel_engine::covers::decode(file)
            .map_err(|error| failed(format!("the picture cannot be read: {error}")))?;
        let size = (original.width(), original.height());
        let (crop, lacks_face) = if role == ArtworkRole::Header {
            (header_crop(size.0, size.1), false)
        } else {
            let detector = self.detector.get_or_init(|| {
                let detector = ritornel_crop::Detector::new();
                detector.map_err(|error| error.to_string())
            });
            let detector = detector.as_ref().map_err(|why| failed(why.clone()))?;
            let portrait = detector.analyze_portrait(&original);
            let portrait = portrait.map_err(|error| failed(error.to_string()))?;
            (Some(portrait.crop), !portrait.has_face)
        };
        let Some(crop) = crop else { return Ok(None) };
        let made_by = format!("ritornel-crop {CROP_RULE_VERSION}");
        let picture = FetchedPicture::cut_out(file, &crop.apply(&original), size, &made_by)?;
        Ok(Some(Cut {
            picture,
            lacks_face,
        }))
    }

    /// Without the feature nobody is asked for a picture of an artist.
    #[cfg(not(feature = "artist-pictures"))]
    fn cut_artist(&self, _: &[u8], _: ArtworkRole) -> Result<Option<Cut>, CoverError> {
        Ok(None)
    }
}
