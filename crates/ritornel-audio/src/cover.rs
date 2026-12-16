//! Bounded cover image decoding and JPEG scaling shared by catalog and transcode.

use image::ImageDecoder;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use std::borrow::Cow;
use std::io::Cursor;

/// Quality used for scaled cover JPEGs.
pub const COVER_QUALITY: u8 = 85;

/// Longest decoded picture side in pixels.
pub const MAX_COVER_SIDE: u32 = 8_192;

/// The most memory a decoded picture buffer may take: 64 MiB holds one of
/// 4,096 pixels square with alpha, or about 4,700 without, while keeping a
/// decoder that also holds a working buffer (such as lossless WebP) well below
/// that ceiling times two and a half.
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

/// Scales `decoded` to fit `max_side` on its longer side without upscaling.
pub fn scale_image<'a>(
    decoded: Cow<'a, image::DynamicImage>,
    max_side: u32,
) -> Cow<'a, image::DynamicImage> {
    let longer = decoded.width().max(decoded.height());
    if longer > max_side {
        // Triangle is a bilinear filter: plenty for scaling down a cover,
        // and several times quicker than Lanczos.
        Cow::Owned(decoded.resize(max_side, max_side, FilterType::Triangle))
    } else {
        decoded
    }
}

/// Encodes `image` as an RGB JPEG without copying when it is already RGB8.
pub fn encode_jpeg(image: &image::DynamicImage) -> Result<Vec<u8>, image::ImageError> {
    let mut jpeg = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut jpeg, COVER_QUALITY);
    match image.as_rgb8() {
        Some(rgb) => encoder.encode_image(rgb)?,
        None => encoder.encode_image(&image.to_rgb8())?,
    }
    Ok(jpeg)
}

/// Scales `decoded` to fit `max_side` on its longer side without upscaling,
/// encoding the result as an RGB JPEG.
pub fn scale_jpeg(
    decoded: Cow<'_, image::DynamicImage>,
    max_side: u32,
) -> Result<Vec<u8>, image::ImageError> {
    let scaled = scale_image(decoded, max_side);
    encode_jpeg(&scaled)
}
