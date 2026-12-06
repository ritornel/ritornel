//! Bounded cover image decoding and JPEG scaling shared by catalog and transcode.

use image::ImageDecoder;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use std::io::Cursor;

/// Quality used for scaled cover JPEGs.
pub const COVER_QUALITY: u8 = 85;

/// Longest decoded picture side in pixels.
pub const MAX_COVER_SIDE: u32 = 8_192;

/// Most memory a decoded picture buffer may take (64 MiB).
pub const MAX_COVER_DECODED_BYTES: u64 = 64 << 20;

/// Decodes a picture from `bytes`, rejecting headers whose dimensions or buffer
/// allocation exceed the cover limits and applying any EXIF orientation.
pub fn decode(bytes: &[u8]) -> Result<image::DynamicImage, image::ImageError> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_COVER_SIDE);
    limits.max_image_height = Some(MAX_COVER_SIDE);
    limits.max_alloc = Some(MAX_COVER_DECODED_BYTES);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder()?;
    // Reserve the output buffer separately from the decoder's working memory.
    limits.reserve(decoder.total_bytes())?;
    decoder.set_limits(limits)?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut image = image::DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(image)
}

/// Scales `decoded` to fit `max_side` on its longer side without upscaling,
/// encoding the result as an RGB JPEG.
pub fn scale_jpeg(
    decoded: &image::DynamicImage,
    max_side: u32,
) -> Result<Vec<u8>, image::ImageError> {
    let longer = decoded.width().max(decoded.height());
    let scaled = if longer > max_side {
        // Triangle is a bilinear filter: plenty for scaling down a cover,
        // and several times quicker than Lanczos.
        decoded.resize(max_side, max_side, FilterType::Triangle)
    } else {
        decoded.clone()
    };
    let rgb = scaled.to_rgb8();
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, COVER_QUALITY).encode_image(&rgb)?;
    Ok(jpeg)
}
