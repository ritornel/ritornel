//! Cuts what an artist's page shows out of what was downloaded: a square around the
//! face for a portrait, and a band for a header. See "Crops" in
//! docs/internals/artwork.md.

use ritornel_engine::artwork::ArtworkRole;
use ritornel_engine::covers::{CoverError, FetchedPicture};
use ritornel_source::SubjectKind;

/// What is shown of a downloaded picture.
#[derive(Debug)]
pub(super) struct Cut {
    pub(super) picture: FetchedPicture,
    /// A portrait without a face can only be picked, except for a group.
    pub(super) only_picked: bool,
}

/// Finds faces. The model is read for the first artist picture.
#[derive(Debug, Default)]
pub(crate) struct Cropper {
    #[cfg(feature = "artist-pictures")]
    detector: std::sync::OnceLock<Result<ritornel_crop::Detector, String>>,
}

impl Cropper {
    /// The picture to keep of a downloaded file, or `None` where it is none to use. An
    /// error is no word about the picture. All of it is decoded, so this is for a
    /// thread that may wait.
    pub(super) fn cut(
        &self,
        file: Vec<u8>,
        role: ArtworkRole,
        kind: SubjectKind,
    ) -> Result<Option<Cut>, CoverError> {
        if role == ArtworkRole::Cover {
            let whole = FetchedPicture::decode(file)?;
            return Ok(Some(Cut {
                picture: whole,
                only_picked: false,
            }));
        }
        self.cut_artist(&file, role, kind)
    }

    #[cfg(feature = "artist-pictures")]
    fn cut_artist(
        &self,
        file: &[u8],
        role: ArtworkRole,
        kind: SubjectKind,
    ) -> Result<Option<Cut>, CoverError> {
        use ritornel_crop::{Framing, has_face, header_crop, portrait_crop};

        let failed = |why: String| CoverError::Failed(why);
        // Turned as its EXIF says, and at its full size.
        let original = ritornel_engine::covers::decode(file)
            .map_err(|error| failed(format!("the picture cannot be read: {error}")))?;
        let size = (original.width(), original.height());
        // Group portraits always use the central square and need no face check.
        let faces = if kind == SubjectKind::Group && role != ArtworkRole::Header {
            Vec::new()
        } else {
            let detector = self
                .detector
                .get_or_init(|| ritornel_crop::Detector::new().map_err(|error| error.to_string()));
            detector
                .as_ref()
                .map_err(|why| failed(why.clone()))?
                .detect(&original)
                .map_err(|error| failed(error.to_string()))?
        };
        let (crop, only_picked) = if role == ArtworkRole::Header {
            (header_crop(size.0, size.1, &faces), false)
        } else {
            let framing = match kind {
                SubjectKind::Person => Framing::Person,
                SubjectKind::Group => Framing::Group,
                SubjectKind::Other | SubjectKind::Unknown => Framing::Unknown,
            };
            let crop = portrait_crop(size.0, size.1, &faces, framing);
            (crop, kind != SubjectKind::Group && !has_face(&faces))
        };
        let Some(crop) = crop else { return Ok(None) };
        let made_by = format!("ritornel-crop {}", ritornel_crop::CROP_RULE_VERSION);
        let picture = FetchedPicture::cut_out(file, &crop.apply(&original), size, &made_by)?;
        Ok(Some(Cut {
            picture,
            only_picked,
        }))
    }

    /// Without the feature nobody is asked for a picture of an artist.
    #[cfg(not(feature = "artist-pictures"))]
    fn cut_artist(
        &self,
        _: &[u8],
        _: ArtworkRole,
        _: SubjectKind,
    ) -> Result<Option<Cut>, CoverError> {
        Ok(None)
    }
}
