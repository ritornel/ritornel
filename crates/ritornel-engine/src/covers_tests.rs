//! Covers from an invented library: rendered to a size and kept, missing
//! when their file has gone, and new when the image changes. And covers of
//! a scanned root: a picture embedded in a file and a folder image, each
//! read only while it is still the picture the scan recorded.

use ritornel_contract::{Id, ListParams};
use ritornel_store::{InvalidationSet, WriteScope};

use crate::WriteRequest;
use crate::covers::{CoverError, Covers};
use crate::invent::testing::{Library, library};
use crate::invent::{Churn, Churned};
use crate::scan_tests::Rig;

fn covers(library: &Library) -> Covers {
    Covers::new(&library.scratch.path().join("cache")).unwrap()
}

/// The art of the first tiles that have some.
fn arts(library: &Library) -> Vec<Id> {
    library
        .store
        .list_albums(&ListParams::default())
        .unwrap()
        .items
        .into_iter()
        .filter_map(|album| album.image_id.map(Into::into))
        .collect()
}

fn write(library: &Library, sql: &'static str) {
    library
        .store
        .write(
            WriteRequest {
                method: "test.write",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                write.connection().execute_batch(sql)?;
                Ok(String::new())
            },
        )
        .unwrap();
}

#[test]
fn a_cover_is_scaled_to_fit_its_size_and_kept_for_next_time() {
    let library = library(10);
    let covers = covers(&library);
    let art = arts(&library)[0];
    assert!(covers.cached(art, 64).is_none());
    let rendered = covers
        .render(&library.store, &library.servers, art, 64)
        .unwrap();
    let decoded = image::load_from_memory(&rendered.bytes).unwrap();
    assert_eq!(decoded.width().max(decoded.height()), 64);
    assert_eq!(covers.cached(art, 64), Some(rendered.bytes));
    // Nothing is left half-written.
    let left: Vec<_> = std::fs::read_dir(library.scratch.path().join("cache/tmp"))
        .unwrap()
        .collect();
    assert!(left.is_empty());
    // A picture smaller than the size is never scaled up. The invented
    // covers here are 100 to 140 pixels.
    let big = covers
        .render(&library.store, &library.servers, art, 1024)
        .unwrap();
    let decoded = image::load_from_memory(&big.bytes).unwrap();
    assert!((100..=140).contains(&decoded.width()));
}

#[test]
fn a_size_that_is_not_a_bucket_and_an_unknown_picture_are_refused() {
    let library = library(5);
    let covers = covers(&library);
    let art = arts(&library)[0];
    assert!(matches!(
        covers.render(&library.store, &library.servers, art, 100),
        Err(CoverError::BadSize)
    ));
    assert!(matches!(
        covers.render(
            &library.store,
            &library.servers,
            Id::from_bytes([7; 16]),
            64
        ),
        Err(CoverError::NotFound)
    ));
}

#[test]
fn a_cover_whose_file_has_gone_is_not_found() {
    let library = library(5);
    let covers = covers(&library);
    for art in arts(&library) {
        // Every folder image of the record is removed.
        let sources = library.store.picture_sources(art).unwrap();
        let roots = library.servers.roots().unwrap();
        let (_, root) = roots
            .iter()
            .find(|(name, _)| *name == sources[0].root)
            .unwrap();
        let file = std::path::Path::new(root).join(&sources[0].path);
        std::fs::remove_file(file.parent().unwrap().join("cover.jpg")).unwrap();
        assert!(matches!(
            covers.render(&library.store, &library.servers, art, 64),
            Err(CoverError::NotFound)
        ));
    }
    // A file that is known to be missing is not even looked for.
    write(&library, "UPDATE source_item SET missing_since_ms = 1");
    let art = arts(&library).into_iter().next();
    assert!(art.is_none_or(|art| library.store.picture_sources(art).unwrap().is_empty()));
}

#[test]
fn a_changed_image_is_a_new_art_id_and_the_old_one_is_kept() {
    let library = library(20);
    let covers = covers(&library);
    let before = arts(&library);
    let first = covers
        .render(&library.store, &library.servers, before[0], 64)
        .unwrap();
    let mut churn = Churn::start(
        &library.store,
        &library.servers,
        5,
        crate::invent::testing::NOW,
    )
    .unwrap();
    // Steps until one replaces a cover.
    loop {
        if churn.step(&library.store).unwrap() == Churned::Recovered {
            break;
        }
    }
    let after = arts(&library);
    let new: Vec<_> = after.iter().filter(|art| !before.contains(art)).collect();
    assert!(!new.is_empty());
    for art in new {
        covers
            .render(&library.store, &library.servers, *art, 64)
            .unwrap();
    }
    // The cover served before under its ID is the same bytes still.
    assert_eq!(covers.cached(before[0], 64), Some(first.bytes));
}

/// The ID at the start of a row, which comes back as hex.
fn row_id(row: &str) -> Id {
    let hex = row.split('|').next().unwrap();
    let mut bytes = [0; 16];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).unwrap();
    }
    Id::from_bytes(bytes)
}

fn picture(width: u32, height: u32, format: image::ImageFormat) -> Vec<u8> {
    let mut written = std::io::Cursor::new(Vec::new());
    image::RgbImage::from_pixel(width, height, image::Rgb([200, 30, 30]))
        .write_to(&mut written, format)
        .unwrap();
    written.into_inner()
}

/// The only cover of a scanned folder whose image is `name`, rendered.
fn rendered(
    rig: &mut Rig,
    name: &str,
    image: &[u8],
) -> Result<crate::covers::Rendered, CoverError> {
    rig.put("Other/01.flac", "b.flac");
    let root = std::path::PathBuf::from(&rig.server.roots().unwrap()[0].1);
    std::fs::write(root.join("Other").join(name), image).unwrap();
    rig.scan();
    let rows = rig.rows("SELECT public_uuid, content_hash FROM image");
    let [row] = &rows[..] else {
        panic!("{name}: {rows:?}");
    };
    Covers::new(&root.join("../cache"))
        .unwrap()
        .render(&rig.library, &rig.server, row_id(row), 64)
}

#[test]
#[cfg(feature = "extra-image-formats")]
fn a_picture_of_any_format_read_is_served_as_a_jpeg() {
    use image::ImageFormat;
    for format in [ImageFormat::Gif, ImageFormat::WebP, ImageFormat::Bmp] {
        let extension = format.extensions_str()[0];
        // A folder's image is found by its name, and then known by its bytes,
        // whatever the name says.
        for name in [format!("cover.{extension}"), "cover.jpg".to_owned()] {
            let mut rig = Rig::new();
            let rendered = rendered(&mut rig, &name, &picture(80, 40, format)).unwrap();
            let decoded =
                image::load_from_memory_with_format(&rendered.bytes, ImageFormat::Jpeg).unwrap();
            assert_eq!((decoded.width(), decoded.height()), (64, 32), "{name}");
            assert_eq!(
                rig.rows("SELECT mime_type, width, height FROM image"),
                [format!("{}|80|40", format.to_mime_type())],
                "{name}"
            );
        }
    }
}

#[test]
fn a_jpeg_with_exif_orientation_is_rotated_before_scaling() {
    use image::{ImageEncoder, Rgb, RgbImage, codecs::jpeg::JpegEncoder};
    let pixels = RgbImage::from_fn(80, 40, |x, _| {
        if x < 40 {
            Rgb([250, 0, 0])
        } else {
            Rgb([0, 0, 250])
        }
    });
    // The left half is red and the right half blue. Check both a quarter turn
    // (6) and a mirror (2), including the pixel positions after scaling.
    for (orientation, size, red, blue) in [
        (6, (32, 64), (16, 8), (16, 56)),
        (2, (64, 32), (56, 16), (8, 16)),
    ] {
        let mut bytes = Vec::new();
        let mut encoder = JpegEncoder::new(&mut bytes);
        // Little-endian TIFF with one SHORT entry for Orientation.
        let mut exif = vec![
            0x49, 0x49, 42, 0, 8, 0, 0, 0, 1, 0, 0x12, 1, 3, 0, 1, 0, 0, 0,
        ];
        exif.extend_from_slice(&[orientation, 0, 0, 0, 0, 0, 0, 0]);
        encoder.set_exif_metadata(exif).unwrap();
        encoder.encode_image(&pixels).unwrap();
        let cover = rendered(&mut Rig::new(), "cover.jpg", &bytes).unwrap();
        let image = image::load_from_memory(&cover.bytes).unwrap().to_rgb8();
        assert_eq!(image.dimensions(), size);
        assert!(image.get_pixel(red.0, red.1)[0] > 200);
        assert!(image.get_pixel(blue.0, blue.1)[2] > 200);
    }
}

#[test]
#[cfg(feature = "extra-image-formats")]
fn a_webp_with_unreadable_exif_keeps_its_pixels() {
    use image::{
        ExtendedColorType, ImageDecoder, ImageEncoder,
        codecs::webp::{WebPDecoder, WebPEncoder},
    };
    let mut bytes = Vec::new();
    let mut encoder = WebPEncoder::new_lossless(&mut bytes);
    encoder.set_exif_metadata(b"testExif".to_vec()).unwrap();
    encoder
        .write_image(&[255, 0, 0, 0, 0, 255], 2, 1, ExtendedColorType::Rgb8)
        .unwrap();
    // The encoder writes EXIF last. Leave its chunk header and all image data intact.
    assert!(bytes.ends_with(b"testExif"));
    bytes.pop();
    assert!(
        WebPDecoder::new(std::io::Cursor::new(&bytes))
            .unwrap()
            .orientation()
            .is_err()
    );
    let decoded = crate::covers::decode(&bytes).unwrap().to_rgb8();
    assert_eq!(decoded.dimensions(), (2, 1));
    assert_eq!(decoded.as_raw(), &[255, 0, 0, 0, 0, 255]);
}

#[test]
fn a_picture_too_large_to_be_a_cover_is_refused() {
    use image::ImageFormat;
    for (format, width, height) in [
        (ImageFormat::Png, 8_193, 1),
        (ImageFormat::Png, 1, 8_193),
        #[cfg(feature = "extra-image-formats")]
        (ImageFormat::Gif, 1, 8_193),
    ] {
        let bytes = picture(width, height, format);
        let mut rig = Rig::new();
        let name = format!("cover.{}", format.extensions_str()[0]);
        let refused = rendered(&mut rig, &name, &bytes);
        assert!(matches!(refused, Err(CoverError::Failed(_))), "{refused:?}");
        assert!(matches!(
            crate::covers::decode(&bytes),
            Err(image::ImageError::Limits(_))
        ));
    }
    // The largest sides are decoded.
    assert!(crate::covers::decode(&picture(8_192, 1, ImageFormat::Png)).is_ok());
}

#[test]
#[cfg(feature = "extra-image-formats")]
fn large_bmp_and_webp_headers_are_refused_before_decoding_pixels() {
    use image::ImageFormat;
    // Both at once are more than is held in memory, and a header that claims
    // them is refused with no pixel read.
    let mut claims = picture(1, 1, ImageFormat::Bmp);
    for at in [18, 22] {
        claims[at..at + 4].copy_from_slice(&8_192_u32.to_le_bytes());
    }
    assert!(matches!(
        crate::covers::decode(&claims),
        Err(image::ImageError::Limits(_))
    ));
    // A lossless WebP within the side cap but over the decoded buffer cap is
    // refused from its header too, before the decoder allocates working pixels.
    let mut webp = picture(1, 1, ImageFormat::WebP);
    assert_eq!(&webp[12..16], b"VP8L");
    let head = u32::from_le_bytes(webp[21..25].try_into().unwrap());
    let wide = (head & !0x0fff_ffff) | 4_999 | (4_999 << 14);
    webp[21..25].copy_from_slice(&wide.to_le_bytes());
    assert!(matches!(
        crate::covers::decode(&webp),
        Err(image::ImageError::Limits(_))
    ));
}

#[test]
fn a_scanned_picture_is_read_from_its_file_while_it_is_the_same_picture() {
    let mut rig = Rig::new();
    // `a.flac` has an 8 by 8 PNG embedded. `b.flac` has none, and a folder
    // image beside it.
    rig.put("Tin Weather/01.flac", "a.flac");
    rig.put("Other/01.flac", "b.flac");
    let roots = rig.server.roots().unwrap();
    let root = std::path::PathBuf::from(&roots[0].1);
    let folder_image = |width, height| {
        crate::covers::scale(&image::DynamicImage::new_rgb8(width, height), 1024).unwrap()
    };
    std::fs::write(root.join("Other/cover.jpg"), folder_image(40, 30)).unwrap();
    rig.scan();
    let pictures = rig.rows(
        "SELECT p.public_uuid, rp.source_kind FROM image p
         JOIN revision_image rp ON rp.image_id = p.id ORDER BY rp.source_kind",
    );
    let [embedded, folder] = &pictures[..] else {
        panic!("{pictures:?}");
    };
    assert!(embedded.ends_with("|embedded") && folder.ends_with("|folder_image"));
    let cache = Covers::new(&root.join("../cache")).unwrap();
    let size = |art: Id| {
        let rendered = cache.render(&rig.library, &rig.server, art, 64).unwrap();
        let decoded = image::load_from_memory(&rendered.bytes).unwrap();
        (decoded.width(), decoded.height())
    };
    assert_eq!(size(row_id(embedded)), (8, 8));
    assert_eq!(size(row_id(folder)), (40, 30));
    // A folder image replaced since the scan is another picture: the one
    // recorded is not there any more.
    std::fs::write(root.join("Other/cover.jpg"), folder_image(60, 20)).unwrap();
    std::fs::remove_file(cache.path(row_id(folder), 64)).unwrap();
    assert!(matches!(
        cache.render(&rig.library, &rig.server, row_id(folder), 64),
        Err(CoverError::NotFound)
    ));
}

#[test]
fn a_picture_whose_folder_became_a_link_out_of_its_root_is_not_read() {
    let mut rig = Rig::new();
    rig.put("Tin Weather/01.flac", "a.flac");
    rig.put("Other/01.flac", "b.flac");
    let root = std::path::PathBuf::from(&rig.server.roots().unwrap()[0].1);
    let image = crate::covers::scale(&image::DynamicImage::new_rgb8(40, 30), 1024).unwrap();
    std::fs::write(root.join("Other/cover.jpg"), &image).unwrap();
    rig.scan();
    let arts: Vec<Id> = rig
        .library
        .read(|db| {
            let mut statement = db.prepare("SELECT public_uuid FROM image ORDER BY id")?;
            let rows = statement.query_map([], |row| Ok(Id::from_bytes(row.get(0)?)))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap();
    assert_eq!(arts.len(), 2);
    // Each folder is moved out of the root, and a link to it put in its
    // place: the same bytes are there by the same path, outside the root.
    let outside = root.join("../outside");
    std::fs::create_dir_all(&outside).unwrap();
    for folder in ["Tin Weather", "Other"] {
        std::fs::rename(root.join(folder), outside.join(folder)).unwrap();
        crate::platform::link_folder(&outside.join(folder), &root.join(folder));
    }
    assert!(root.join("Other/cover.jpg").is_file());
    let cache = Covers::new(&root.join("../cache")).unwrap();
    for art in arts {
        assert!(
            matches!(
                cache.render(&rig.library, &rig.server, art, 64),
                Err(CoverError::NotFound)
            ),
            "{art}"
        );
        assert_eq!(cache.quick_color(art), None);
    }
}

#[test]
fn repeated_folder_art_leaves_room_for_a_readable_copy() {
    let mut rig = Rig::new();
    for n in 0..9 {
        rig.put(&format!("First/{n}.flac"), "b.flac");
    }
    rig.put("Second/1.flac", "b.flac");
    let root = std::path::PathBuf::from(&rig.server.roots().unwrap()[0].1);
    let bytes = crate::covers::scale(&image::DynamicImage::new_rgb8(32, 24), 64).unwrap();
    for name in ["First", "Second"] {
        std::fs::write(root.join(name).join("cover.jpg"), &bytes).unwrap();
    }
    rig.scan();
    let art = rig
        .library
        .read(|db| {
            let id = db.query_row("SELECT public_uuid FROM image", [], |row| row.get(0))?;
            Ok(Id::from_bytes(id))
        })
        .unwrap();
    std::fs::remove_file(root.join("First/cover.jpg")).unwrap();
    assert_eq!(rig.library.picture_sources(art).unwrap().len(), 2);
    Covers::new(&root.join("../cache"))
        .unwrap()
        .render(&rig.library, &rig.server, art, 64)
        .unwrap();
}

#[test]
fn a_colour_is_kept_with_the_covers_whether_a_cover_was_made_first_or_not() {
    let library = library(10);
    let covers = covers(&library);
    let arts = arts(&library);
    // Clear stored colours to test the lazy fallback path.
    write(&library, "UPDATE image SET dominant_color = NULL");
    // Asked for before any cover of it was made: from its source.
    let first = arts[0];
    assert_eq!(covers.cached_color(first), None);
    let color = covers
        .color(&library.store, &library.servers, first)
        .unwrap();
    assert!(color.is_some(), "a painted cover has a colour");
    assert_eq!(covers.cached_color(first), Some(color));
    assert_eq!(library.store.image_color(first).unwrap(), color);
    // Made with a cover, from the picture decoded for it.
    let second = arts[1];
    covers
        .render(&library.store, &library.servers, second, 64)
        .unwrap();
    let kept = covers
        .cached_color(second)
        .expect("kept when the cover was made");
    assert_eq!(
        covers
            .color(&library.store, &library.servers, second)
            .unwrap(),
        kept
    );
    // A picture that is not there has none to give.
    assert!(matches!(
        covers.color(&library.store, &library.servers, Id::from_bytes([3; 16])),
        Err(CoverError::NotFound)
    ));
}

#[test]
fn a_colour_kept_tells_library_subscribers_nothing() {
    let library = library(5);
    let covers = covers(&library);
    let art = arts(&library)[0];
    write(&library, "UPDATE image SET dominant_color = NULL");
    let told = crate::testing::told(&library.store);
    covers.color(&library.store, &library.servers, art).unwrap();
    // A page shows its cover's colour from its next read.
    assert_eq!(told.since(), [("image.color", vec![])]);
}

#[test]
fn released_library_still_serves_cover_colour() {
    let library = library(5);
    let covers = covers(&library);
    let art = arts(&library)[0];
    write(
        &library,
        "UPDATE image SET dominant_color = NULL;
         UPDATE library_meta SET hub_server_id = NULL;",
    );
    let color = covers.color(&library.store, &library.servers, art).unwrap();
    assert!(color.is_some());
    assert_eq!(library.store.image_color(art).unwrap(), None);
}

#[test]
fn a_quick_colour_comes_from_the_cache_or_a_cover_made_and_never_from_the_source() {
    let library = library(10);
    let covers = covers(&library);
    let art = arts(&library)[0];
    // Nothing made yet: it would take the source, so there is none quickly.
    assert_eq!(covers.quick_color(art), None);
    assert_eq!(covers.cached_color(art), None);
    // A cover made, with its colour lost: worked out from the cover alone.
    covers
        .render(&library.store, &library.servers, art, 64)
        .unwrap();
    assert!(
        covers.cached_color(art).is_some(),
        "kept when the cover was made"
    );
    let cache = library.scratch.path().join("cache/covers");
    std::fs::remove_file(cache.join(format!("{art}.color"))).unwrap();
    let quick = covers.quick_color(art).expect("from the cover made");
    assert!(quick.is_some(), "a painted cover has a colour");
    assert_eq!(covers.cached_color(art), Some(quick));
    // From its source, by what the library says of it, as a cover thread
    // works it out.
    let other = arts(&library)[1];
    let sources = library.store.picture_sources(other).unwrap();
    let roots = library.servers.roots().unwrap();
    let color = covers.color_from(other, &roots, &sources).unwrap();
    assert_eq!(covers.quick_color(other), Some(color));
    assert!(matches!(
        covers.color_from(other, &roots, &[]),
        Ok(found) if found == color
    ));
    assert!(matches!(
        covers.color_from(Id::from_bytes([3; 16]), &roots, &[]),
        Err(CoverError::NotFound)
    ));
}

#[test]
fn truncated_cached_cover_is_missed_and_replaced_on_render() {
    let library = library(5);
    let covers = covers(&library);
    let art = arts(&library)[0];
    let path = covers.path(art, 64);

    for corrupt in [
        &b""[..],
        &b"\xff\xd8\xff\xe0truncated"[..],
        &b"not-jpeg\xff\xd9"[..],
    ] {
        std::fs::write(&path, corrupt).unwrap();
        assert_eq!(covers.cached(art, 64), None);
        assert_eq!(covers.cached_path(art, 64), None);
    }

    let rendered = covers
        .render(&library.store, &library.servers, art, 64)
        .unwrap();
    assert!(Covers::is_complete_jpeg(&rendered.bytes));
    assert_eq!(covers.cached(art, 64), Some(rendered.bytes));
    assert_eq!(covers.cached_path(art, 64), Some(path));
}

#[test]
fn truncated_color_file_is_rejected_and_never_persisted_to_library() {
    let library = library(5);
    let covers = covers(&library);
    let art = arts(&library)[0];
    let color_path = library
        .scratch
        .path()
        .join("cache/covers")
        .join(format!("{art}.color"));

    // Every truncated prefix (including a valid numeric prefix like "212 8"
    // from "212 80\n") or out-of-range value must miss the cache.
    for bad in [
        "",
        "212 8",
        "212 80",
        "none",
        "212 80 extra\n",
        "360 50\n",
        "212 101\n",
        "\0\0\0\n",
    ] {
        std::fs::write(&color_path, bad).unwrap();
        assert_eq!(
            covers.cached_color(art),
            None,
            "accepted bad color: {bad:?}"
        );
    }

    // With a truncated "212 8" on disk, Covers::color must recompute from the
    // source instead of persisting saturation 8 into library.db.
    write(&library, "UPDATE image SET dominant_color = NULL");
    std::fs::write(&color_path, "212 8").unwrap();
    let real = covers.color(&library.store, &library.servers, art).unwrap();
    assert!(real.is_some());
    assert_ne!(
        real,
        Some(ritornel_contract::DominantColor {
            hue: 212,
            saturation: 8,
        })
    );
    assert_eq!(library.store.image_color(art).unwrap(), real);
    assert_eq!(covers.cached_color(art), Some(real));
}

#[test]
fn encode_jpeg_handles_rgb8_and_rgba8_inputs() {
    let rgb = image::DynamicImage::new_rgb8(80, 60);
    let rgba = image::DynamicImage::new_rgba8(80, 60);
    for img in [rgb, rgba] {
        let bytes = ritornel_audio::cover::scale_jpeg(std::borrow::Cow::Owned(img), 64).unwrap();
        assert!(Covers::is_complete_jpeg(&bytes));
        let decoded = image::load_from_memory(&bytes).unwrap();
        assert_eq!(decoded.width().max(decoded.height()), 64);
    }
}

fn solid_jpeg(rgb: [u8; 3]) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(48, 48, image::Rgb(rgb));
    crate::covers::scale(&image::DynamicImage::ImageRgb8(img), 64).unwrap()
}

fn all_images(
    library: &crate::LibraryStore,
) -> Vec<(Id, Option<ritornel_contract::DominantColor>)> {
    library
        .read(|db| {
            let mut stmt =
                db.prepare("SELECT public_uuid, dominant_color FROM image ORDER BY id")?;
            let rows = stmt.query_map([], |row| {
                let id = Id::from_bytes(row.get::<_, [u8; 16]>(0)?);
                let packed: Option<i64> = row.get(1)?;
                let color = packed.map(|value| ritornel_contract::DominantColor {
                    hue: (value >> 8) as u16,
                    saturation: (value & 255) as u8,
                });
                Ok((id, color))
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap()
}

#[test]
fn scan_and_fill_populate_pictures_later_additions_and_replaced_covers() {
    use std::sync::atomic::AtomicBool;

    let mut rig = Rig::new();
    rig.put("Album A/01.flac", "b.flac");
    let root = std::path::PathBuf::from(&rig.server.roots().unwrap()[0].1);
    std::fs::write(root.join("Album A/cover.jpg"), solid_jpeg([205, 40, 40])).unwrap();
    rig.scan();

    // Scan populates dominant_color inline on insert without opening any page.
    let first = all_images(&rig.library);
    assert_eq!(first.len(), 1);
    let red = first[0].1.expect("red cover colour stored on scan");
    assert!(red.hue <= 15 || red.hue >= 345, "{red:?}");

    // Clearing dominant_color simulates a pre-existing library: the background
    // fill pass restores the exact same colour.
    rig.library
        .write(
            WriteRequest {
                method: "test.write",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::NONE),
            |write| {
                write
                    .connection()
                    .execute("UPDATE image SET dominant_color = NULL", [])?;
                Ok(String::new())
            },
        )
        .unwrap();
    let cache = Covers::new(&root.join("../cache")).unwrap();
    let stop = AtomicBool::new(false);
    let stats = cache
        .fill_missing_colors(&rig.library, &rig.server, 16, &stop)
        .unwrap();
    assert_eq!(
        (stats.decoded, stats.stored, stats.interrupted),
        (1, 1, false)
    );
    assert_eq!(all_images(&rig.library)[0].1, Some(red));

    // A second album added later gets its colour inline on rescan, and the
    // background pass has nothing left to decode.
    rig.put("Album B/01.flac", "b.flac");
    std::fs::write(root.join("Album B/cover.jpg"), solid_jpeg([40, 80, 210])).unwrap();
    rig.scan();
    let second = all_images(&rig.library);
    assert_eq!(second.len(), 2);
    let blue = second[1].1.expect("blue cover colour stored on rescan");
    assert!((210..=240).contains(&blue.hue), "{blue:?}");
    let stats = cache
        .fill_missing_colors(&rig.library, &rig.server, 16, &stop)
        .unwrap();
    assert_eq!((stats.examined, stats.decoded, stats.stored), (0, 0, 0));

    // Replacing a cover creates a new image row and stores its new colour.
    std::fs::write(root.join("Album A/cover.jpg"), solid_jpeg([45, 195, 65])).unwrap();
    rig.scan();
    let after = all_images(&rig.library);
    assert_eq!(after.len(), 3);
    let green = after[2].1.expect("green replacement cover colour stored");
    assert!((110..=150).contains(&green.hue), "{green:?}");
    assert_ne!(green.hue, red.hue);
}

#[test]
fn undecodable_and_grey_pictures_are_remembered_and_never_loop() {
    use std::sync::atomic::AtomicBool;

    let mut rig = Rig::new();
    rig.put("Corrupt/01.flac", "b.flac");
    rig.put("Grey/01.flac", "b.flac");
    rig.put("Color/01.flac", "b.flac");
    let root = std::path::PathBuf::from(&rig.server.roots().unwrap()[0].1);
    std::fs::write(root.join("Corrupt/cover.jpg"), b"not-a-valid-image").unwrap();
    std::fs::write(root.join("Grey/cover.jpg"), solid_jpeg([120, 120, 122])).unwrap();
    std::fs::write(root.join("Color/cover.jpg"), solid_jpeg([220, 140, 35])).unwrap();
    rig.scan();

    // The coloured cover was stored inline during scan; corrupt and grey stay
    // NULL until the background pass records their cache markers.
    let cache = Covers::new(&root.join("../cache")).unwrap();
    let stop = AtomicBool::new(false);
    let first = cache
        .fill_missing_colors(&rig.library, &rig.server, 16, &stop)
        .unwrap();
    assert_eq!(
        (
            first.examined,
            first.decoded,
            first.stored,
            first.no_color,
            first.failed
        ),
        (2, 2, 0, 1, 1)
    );
    let images = all_images(&rig.library);
    assert_eq!(images.len(), 3);
    assert_eq!(images.iter().filter(|(_, c)| c.is_some()).count(), 1);
    let states: Vec<_> = images
        .iter()
        .map(|(art, _)| cache.cached_color_state(*art))
        .collect();
    assert!(states.contains(&Some(crate::covers::CachedColor::Failed)));
    assert!(states.contains(&Some(crate::covers::CachedColor::None)));

    // Second pass must not decode or retry the undecodable or grey pictures.
    let second = cache
        .fill_missing_colors(&rig.library, &rig.server, 16, &stop)
        .unwrap();
    assert_eq!(
        (
            second.examined,
            second.from_cache,
            second.decoded,
            second.stored
        ),
        (2, 2, 0, 0)
    );
}

#[test]
fn fill_pass_is_interruptible_and_resumes_idempotently() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let library = library(6);
    let covers = covers(&library);
    write(&library, "UPDATE image SET dominant_color = NULL");
    let total = all_images(&library.store).len();
    assert!(
        total >= 3,
        "expected at least 3 invented covers, got {total}"
    );

    // Interrupt immediately: nothing decoded, interrupted flag set.
    let stop = AtomicBool::new(true);
    let stopped = covers
        .fill_missing_colors(&library.store, &library.servers, 2, &stop)
        .unwrap();
    assert!(stopped.interrupted);
    assert_eq!(stopped.stored, 0);

    // Fill one image lazily, then resume the full pass: remaining images are
    // filled and the already-stored one is untouched.
    let first_art = all_images(&library.store)[0].0;
    let lazy_color = covers
        .color(&library.store, &library.servers, first_art)
        .unwrap();
    assert!(lazy_color.is_some());

    stop.store(false, Ordering::Release);
    let resumed = covers
        .fill_missing_colors(&library.store, &library.servers, 2, &stop)
        .unwrap();
    assert!(!resumed.interrupted);
    assert_eq!(resumed.examined, total - 1);
    assert_eq!(resumed.stored, total - 1);
    assert_eq!(library.store.image_color(first_art).unwrap(), lazy_color);
    assert!(all_images(&library.store).iter().all(|(_, c)| c.is_some()));

    // Running again is a no-op.
    let again = covers
        .fill_missing_colors(&library.store, &library.servers, 2, &stop)
        .unwrap();
    assert_eq!((again.examined, again.decoded, again.stored), (0, 0, 0));
}

#[test]
fn eager_invent_fill_and_lazy_color_paths_agree_and_invent_is_deterministic() {
    use std::sync::atomic::AtomicBool;

    let first = library(8);
    let second = library(8);
    let first_colors = all_images(&first.store);
    let second_colors = all_images(&second.store);
    assert!(!first_colors.is_empty());
    assert!(
        first_colors.iter().all(|(_, color)| color.is_some()),
        "invented covers must have dominant_color stored"
    );
    // Same seed produces the exact same sequence of colours.
    let only_colors = |rows: &[(Id, Option<ritornel_contract::DominantColor>)]| {
        rows.iter().map(|(_, c)| *c).collect::<Vec<_>>()
    };
    assert_eq!(only_colors(&first_colors), only_colors(&second_colors));

    // Clearing dominant_color and running the lazy Covers::color path gives
    // the exact same colour for every cover.
    write(&first, "UPDATE image SET dominant_color = NULL");
    let lazy_cache = covers(&first);
    for (art, expected) in &first_colors {
        let lazy = lazy_cache
            .color(&first.store, &first.servers, *art)
            .unwrap();
        assert_eq!(lazy, *expected, "lazy disagreed with invent for {art}");
    }

    // Clearing again and running the background fill path also gives the exact
    // same colour for every cover.
    write(&second, "UPDATE image SET dominant_color = NULL");
    let fill_cache = covers(&second);
    let stop = AtomicBool::new(false);
    let stats = fill_cache
        .fill_missing_colors(&second.store, &second.servers, 4, &stop)
        .unwrap();
    assert_eq!(stats.stored, second_colors.len());
    assert_eq!(all_images(&second.store), second_colors);
}
