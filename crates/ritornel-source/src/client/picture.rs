//! Whether what was downloaded is a picture.

use std::io::Cursor;

use image::{ImageFormat, ImageReader, Limits};

use crate::{Download, Error};

/// The most pixels on a side, and the most memory that a picture takes once it
/// is decoded: what the hub's own covers may have.
const MOST_ON_A_SIDE: u32 = 8_192;
const MOST_DECODED_BYTES: u64 = 64 << 20;

/// A picture that was downloaded and decodes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PictureFile {
    /// The file as it came.
    pub bytes: Vec<u8>,
    /// Its media type.
    pub media_type: &'static str,
    /// How many pixels wide it is.
    pub width: u32,
    /// How many pixels high it is.
    pub height: u32,
}

impl Download {
    /// The picture, if this is a JPEG or a PNG that decodes. All of it is decoded
    /// here, which can take a while: call it where work may block.
    pub fn decode(self) -> Result<PictureFile, Error> {
        let Self(bytes) = self;
        let format = image::guess_format(&bytes).ok();
        let format = format.filter(|of| matches!(of, ImageFormat::Jpeg | ImageFormat::Png));
        let format = format
            .ok_or_else(|| Error::unreadable("what was downloaded is neither a JPEG nor a PNG"))?;
        let mut limits = Limits::default();
        limits.max_image_width = Some(MOST_ON_A_SIDE);
        limits.max_image_height = Some(MOST_ON_A_SIDE);
        limits.max_alloc = Some(MOST_DECODED_BYTES);
        let mut reader = ImageReader::with_format(Cursor::new(&bytes), format);
        reader.limits(limits);
        let picture = reader
            .decode()
            .map_err(|_| Error::unreadable("the picture that was downloaded cannot be decoded"))?;
        Ok(PictureFile {
            media_type: format.to_mime_type(),
            width: picture.width(),
            height: picture.height(),
            bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use image::DynamicImage;

    use super::*;

    fn png(picture: &DynamicImage) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        picture.write_to(&mut bytes, ImageFormat::Png).unwrap();
        bytes.into_inner()
    }

    #[test]
    fn what_does_not_decode_is_no_picture() {
        let whole = png(&DynamicImage::new_luma8(64, 64));
        let decode = |bytes: &[u8]| Download(bytes.to_vec()).decode();
        assert!(decode(&whole).is_ok());
        for (bytes, why) in [
            (&b""[..], "what was downloaded is neither a JPEG nor a PNG"),
            (
                b"<html>Gone</html>",
                "what was downloaded is neither a JPEG nor a PNG",
            ),
            (b"GIF89a", "what was downloaded is neither a JPEG nor a PNG"),
            (
                &whole[..60],
                "the picture that was downloaded cannot be decoded",
            ),
            (
                b"\xff\xd8\xff\xe0",
                "the picture that was downloaded cannot be decoded",
            ),
        ] {
            let failed = decode(bytes).unwrap_err();
            assert_eq!(failed.to_string(), why);
            assert!(failed.is_unreadable());
        }
    }

    #[test]
    fn picture_has_a_largest_size() {
        let grey = |width, height| {
            let picture = DynamicImage::new_luma8(width, height);
            Download(png(&picture)).decode()
        };
        assert!(grey(MOST_ON_A_SIDE, 1).is_ok());
        assert!(grey(MOST_ON_A_SIDE + 1, 1).is_err());
        assert!(grey(1, MOST_ON_A_SIDE + 1).is_err());
        // Three bytes for each pixel: a row more than fit.
        let rows = MOST_DECODED_BYTES / 3 / u64::from(MOST_ON_A_SIDE) + 1;
        let large = DynamicImage::new_rgb8(MOST_ON_A_SIDE, rows as u32);
        assert!(Download(png(&large)).decode().is_err());
    }
}
