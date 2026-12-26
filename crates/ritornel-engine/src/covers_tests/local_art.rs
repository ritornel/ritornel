use std::fs;

use image::ImageFormat;
use ritornel_domain::artwork::ArtworkRole;

use super::{Rig, picture};
use crate::artwork_tests::{covers, on_the_wall};
use crate::media_fixtures::fixtures;

/// Insert a FLAC front cover after STREAMINFO. The block always claims a
/// 600-pixel PNG, even when its payload is missing or corrupt.
fn with_front(bytes: &[u8]) -> Vec<u8> {
    let mut flac = fs::read(fixtures().join("b.flac")).unwrap();
    insert_picture(&mut flac, 3, bytes);
    flac
}

fn insert_picture(flac: &mut Vec<u8>, kind: u32, bytes: &[u8]) {
    let mut block = kind.to_be_bytes().to_vec();
    block.extend(9_u32.to_be_bytes());
    block.extend(b"image/png");
    for value in [0, 600, 600, 24, 0, bytes.len() as u32] {
        block.extend(value.to_be_bytes());
    }
    block.extend(bytes);
    let mut header = (block.len() as u32).to_be_bytes();
    header[0] = 6;
    flac.splice(42..42, header.into_iter().chain(block));
}

fn wants_cover(rig: &Rig) {
    assert_eq!(rig.one("SELECT display_image_id FROM release"), "-");
    assert_eq!(
        rig.library
            .artwork_wanted(ArtworkRole::Cover)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn broken_embedded_front_leaves_cover_lookup_open() {
    let png = picture(400, 400, ImageFormat::Png);
    for bad in [&[][..], b"something else", &png[..33]] {
        let mut rig = Rig::new();
        fs::write(rig.root().join("song.flac"), with_front(bad)).unwrap();
        rig.scan();
        wants_cover(&rig);
        let mime = if bad.len() == 33 {
            "image/png"
        } else {
            "application/octet-stream"
        };
        assert_eq!(
            rig.one(
                "SELECT picture_type, mime_type, width, height, size_bytes
                     FROM revision_image JOIN image ON image.id = image_id"
            ),
            format!("3|{mime}|-|-|{}", bad.len())
        );
        fs::write(rig.root().join("folder.jpg"), &png).unwrap();
        let summary = rig.scan();
        assert_eq!((summary.changed, summary.bytes_read), (1, 0));
        assert_eq!(original(&rig), png);
    }
}

fn original(rig: &Rig) -> Vec<u8> {
    let art = on_the_wall(rig).unwrap();
    let rendered = covers(rig)
        .render(&rig.library, &rig.server, art, 64)
        .unwrap();
    assert!(image::load_from_memory(&rendered.bytes).is_ok());
    rig.library
        .original_cover(art, &rig.server.roots().unwrap())
        .unwrap()
        .unwrap()
}

#[test]
fn sibling_priority_survives_cover_only_rescans() {
    let mut rig = Rig::new();
    let dir = rig.root().join("Quartet - Blue Arc");
    rig.put("Quartet - Blue Arc/01.flac", "b.flac");
    fs::create_dir(dir.join("aRTwork")).unwrap();
    let choices = [
        ("folder.png", 12),
        ("front.bmp", 13),
        ("01 Album Art.png", 300),
        ("Blue_Arc.png", 301),
        ("aRTwork/Front.png", 302),
    ];
    for (name, size) in choices {
        fs::write(dir.join(name), picture(size, size, ImageFormat::Png)).unwrap();
    }
    rig.scan();
    for (name, size) in choices {
        assert_eq!(
            original(&rig),
            picture(size, size, ImageFormat::Png),
            "{name}"
        );
        let revision = rig.revision();
        assert_eq!(rig.scan().unchanged, 1);
        assert_eq!(rig.revision(), revision);
        fs::remove_file(dir.join(name)).unwrap();
        let summary = rig.scan();
        assert_eq!((summary.changed, summary.bytes_read), (1, 0), "{name}");
    }
    wants_cover(&rig);
}

#[test]
fn disc_uses_local_artwork_then_parent_then_parent_artwork() {
    let mut rig = Rig::new();
    rig.put("Amber/Disc 2/01.flac", "b.flac");
    let album = rig.root().join("Amber");
    let disc = album.join("Disc 2");
    let local = disc.join("Artwork/cover.png");
    let parent = album.join("front.jpg");
    let nested = album.join("Artwork/AMBER.png");
    fs::create_dir(disc.join("Artwork")).unwrap();
    fs::create_dir(album.join("Artwork")).unwrap();
    let first = picture(340, 400, ImageFormat::Png);
    let second = picture(301, 301, ImageFormat::Png);
    let third = picture(302, 302, ImageFormat::Png);
    fs::write(&local, &first).unwrap();
    fs::write(&parent, &second).unwrap();
    fs::write(&nested, &third).unwrap();
    rig.scan();
    assert_eq!(original(&rig), first);
    fs::remove_file(local).unwrap();
    assert_eq!(rig.scan().bytes_read, 0);
    assert_eq!(original(&rig), second);
    fs::remove_file(parent).unwrap();
    assert_eq!(rig.scan().bytes_read, 0);
    assert_eq!(original(&rig), third);
    fs::rename(disc.join("01.flac"), disc.join("02.flac")).unwrap();
    assert_eq!(rig.scan().moved, 1);
    assert_eq!(original(&rig), third);
    let revision = rig.revision();
    assert_eq!(rig.scan().unchanged, 1);
    assert_eq!(rig.revision(), revision);
    fs::create_dir(rig.root().join("Elsewhere")).unwrap();
    fs::rename(disc.join("02.flac"), rig.root().join("Elsewhere/02.flac")).unwrap();
    assert_eq!(rig.scan().moved, 1);
    wants_cover(&rig);
}

#[test]
fn nonstandard_pictures_must_decode_large_and_nearly_square() {
    let mut rig = Rig::new();
    rig.put("Orbit/CD1/01.flac", "b.flac");
    let album = rig.root().join("Orbit");
    fs::create_dir(album.join("Artwork")).unwrap();
    fs::create_dir(album.join("CD1/Artwork")).unwrap();
    let square = picture(400, 400, ImageFormat::Png);
    fs::write(album.join("CD1/random.jpg"), &square).unwrap();
    rig.scan();
    wants_cover(&rig);
    for (name, w, h) in [
        ("CD1/01 front.jpg", 299, 300),
        ("CD1/Artwork/cover.jpg", 400, 339),
        ("cover.jpg", 339, 400),
        ("Artwork/front.png", 299, 299),
    ] {
        fs::write(album.join(name), picture(w, h, ImageFormat::Png)).unwrap();
    }
    fs::write(album.join("CD1/albumart.png"), &square[..33]).unwrap();
    fs::write(album.join("CD1/back_cover.jpg"), &square).unwrap();
    rig.scan();
    wants_cover(&rig);
    let revision = rig.revision();
    assert_eq!(rig.scan().unchanged, 1);
    assert_eq!(rig.revision(), revision);
    fs::write(album.join("cover.jpg"), &square).unwrap();
    assert_eq!(rig.scan().bytes_read, 0);
    assert_eq!(original(&rig), square);
}

#[test]
fn resolver_checks_stored_image_facts_before_ranking() {
    let mut rig = Rig::new();
    let png = picture(16, 16, ImageFormat::Png);
    fs::write(rig.root().join("song.flac"), with_front(&png)).unwrap();
    fs::write(
        rig.root().join("front.png"),
        picture(9, 9, ImageFormat::Png),
    )
    .unwrap();
    rig.scan();
    assert_eq!(original(&rig), png);
    for bad in [
        "width = NULL",
        "height = 0",
        "size_bytes = 0",
        "mime_type = 'application/octet-stream'",
    ] {
        let sql = format!(
            "UPDATE image SET width = 16, height = 16, size_bytes = 100, mime_type = 'IMAGE/PNG';
             UPDATE image SET {bad}
             WHERE id = (SELECT image_id FROM revision_image WHERE picture_type = 3)"
        );
        crate::invent::testing::tamper(&rig.library, &sql);
        let (loaded, _) = rig.library.load().unwrap();
        let folder = rig.one("SELECT image_id FROM revision_image WHERE file_name = 'front.png'");
        assert_eq!(
            loaded.items[0].cover.unwrap().raw().to_string(),
            folder,
            "{bad}"
        );
    }
}

fn seed_old_front(rig: &Rig, bytes: &[u8]) {
    let path = "song.flac";
    fs::write(rig.root().join(path), with_front(bytes)).unwrap();
    let mut old = crate::media::read_file(&rig.root(), path, 0, 0, Vec::new());
    old.v = 1;
    old.pictures[0].width = Some(600);
    old.pictures[0].height = Some(600);
    rig.library
        .record(
            crate::WriteRequest {
                method: "scan.step",
                command: None,
                client: None,
            },
            rig.main.row,
            vec![crate::scan_store::RecordOp::New(old)],
            String::new(),
        )
        .unwrap();
}

#[test]
fn rescan_rechecks_unverified_tag_dimensions_once() {
    let mut rig = Rig::new();
    let png = picture(400, 400, ImageFormat::Png);
    seed_old_front(&rig, &png[..33]);
    rig.library.catch_up_catalog().unwrap();
    assert!(on_the_wall(&rig).is_some());
    assert_eq!(rig.scan().changed, 1);
    wants_cover(&rig);
    assert_eq!(rig.rows("SELECT width, height FROM image"), ["-|-"]);
    let revision = rig.revision();
    assert_eq!(rig.scan().bytes_read, 0);
    assert_eq!(rig.revision(), revision);
}

#[test]
fn artwork_file_replaced_by_symlink_is_never_read() {
    let mut rig = Rig::new();
    rig.put("Album/CD1/song.flac", "b.flac");
    let art = rig.root().join("Album/Artwork");
    fs::create_dir(&art).unwrap();
    let cover = art.join("front.png");
    fs::write(&cover, picture(300, 300, ImageFormat::Png)).unwrap();
    rig.scan();
    let id = on_the_wall(&rig).unwrap();
    let outside = rig.scratch.path().join("outside.png");
    fs::rename(&cover, &outside).unwrap();
    crate::platform::link_file(&outside, &cover);
    assert_eq!(
        rig.library
            .original_cover(id, &rig.server.roots().unwrap())
            .unwrap(),
        None
    );
    assert_eq!(rig.scan().bytes_read, 0);
    wants_cover(&rig);
}

#[test]
fn decoded_dimensions_win_when_jpeg_header_walk_stops_early() {
    let mut jpeg = picture(400, 400, ImageFormat::Jpeg);
    assert_eq!(&jpeg[..4], &[0xff, 0xd8, 0xff, 0xe0]);
    let end = 4 + usize::from(u16::from_be_bytes([jpeg[4], jpeg[5]]));
    jpeg.splice(end..end, [0, 0]);
    assert_eq!(ritornel_audio::image_size(&jpeg), None);

    for embedded in [true, false] {
        let mut rig = Rig::new();
        if embedded {
            fs::write(rig.root().join("01.flac"), with_front(&jpeg)).unwrap();
        } else {
            rig.put("01.flac", "b.flac");
            fs::write(rig.root().join("cover.jpg"), &jpeg).unwrap();
        }
        rig.scan();
        assert_eq!(rig.one("SELECT width, height FROM image"), "400|400");
        assert_eq!(original(&rig), jpeg);

        // A fresh read of the same bytes now uses the stored measurement.
        rig.stamp(
            &rig.root()
                .join(if embedded { "01.flac" } else { "cover.jpg" }),
        );
        assert_eq!(rig.scan().changed, 1);
        assert_eq!(rig.one("SELECT width, height FROM image"), "400|400");
        assert_eq!(original(&rig), jpeg);
    }
}

#[test]
fn broken_front_falls_back_to_another_embedded_picture() {
    let mut rig = Rig::new();
    let png = picture(400, 400, ImageFormat::Png);
    let mut flac = fs::read(fixtures().join("b.flac")).unwrap();
    insert_picture(&mut flac, 4, &png);
    insert_picture(&mut flac, 3, &png[..33]);
    fs::write(rig.root().join("01.flac"), flac).unwrap();
    rig.scan();
    assert_eq!(
        rig.rows("SELECT picture_type FROM revision_image ORDER BY position"),
        ["3", "4"]
    );
    assert_eq!(original(&rig), png);
}

#[test]
fn top_level_disc_inherits_cover_from_root() {
    let mut rig = Rig::new();
    rig.put("CD1/01.flac", "b.flac");
    let jpeg = picture(400, 400, ImageFormat::Jpeg);
    fs::write(rig.root().join("cover.jpg"), &jpeg).unwrap();
    rig.scan();
    assert_eq!(
        rig.one("SELECT file_name FROM revision_image"),
        "../cover.jpg"
    );
    assert_eq!(original(&rig), jpeg);
}

#[test]
fn only_standard_siblings_follow_file_links() {
    use crate::platform::{link_file, link_folder};
    let mut rig = Rig::new();
    rig.put("Album/01.flac", "b.flac");
    let album = rig.root().join("Album");
    let outside = rig.scratch.path().join("outside");
    fs::create_dir(&outside).unwrap();
    let target = outside.join("front.jpg");
    let jpeg = picture(400, 400, ImageFormat::Jpeg);
    fs::write(&target, &jpeg).unwrap();
    link_folder(&outside, &album.join("Artwork"));
    link_file(&target, &album.join("FrontCover.jpg"));
    link_file(&target, &album.join("Album.jpg"));
    rig.scan();
    wants_cover(&rig);
    for name in ["cover.jpg", "Folder.JPG", "front.jpg"] {
        let link = album.join(name);
        link_file(&target, &link);
        rig.scan();
        assert_eq!(original(&rig), jpeg);
        assert_eq!(rig.scan().unchanged, 1);
        fs::remove_file(link).unwrap();
    }

    // The same standard name is no longer a sibling when the audio moves down.
    link_file(&target, &album.join("cover.jpg"));
    fs::create_dir(album.join("CD1")).unwrap();
    fs::rename(album.join("01.flac"), album.join("CD1/01.flac")).unwrap();
    rig.scan();
    wants_cover(&rig);
}

#[test]
fn unreadable_artwork_directory_keeps_its_place_before_parent() {
    for disc in ["", "CD1"] {
        let mut rig = Rig::new();
        rig.put("Album/CD1/01.flac", "b.flac");
        let album = rig.root().join("Album");
        let art = album.join(disc).join("Artwork");
        fs::create_dir(&art).unwrap();
        let png = picture(350, 350, ImageFormat::Png);
        fs::write(art.join("front.png"), &png).unwrap();
        if !disc.is_empty() {
            fs::write(
                album.join("cover.jpg"),
                picture(310, 310, ImageFormat::Jpeg),
            )
            .unwrap();
        }
        rig.scan();
        assert_eq!(original(&rig), png);
        let revision = rig.revision();
        crate::platform::set_listable(&art, false);
        let summary = rig.scan();
        crate::platform::set_listable(&art, true);
        assert_eq!(summary.unchanged, 1);
        assert_eq!(rig.revision(), revision);
        assert_eq!(original(&rig), png);
        fs::remove_dir_all(art).unwrap();
        assert_eq!(rig.scan().changed, 1);
    }
}

#[test]
fn cover_only_update_does_not_restore_old_tag_claims() {
    let mut rig = Rig::new();
    let png = picture(400, 400, ImageFormat::Png);
    seed_old_front(&rig, &png);
    // Another copy has already supplied the real dimensions and colour.
    crate::invent::testing::tamper(
        &rig.library,
        "UPDATE image SET width = 400, height = 400, dominant_color = 90",
    );
    rig.library.catch_up_catalog().unwrap();
    // Both folders participate in one batch. The first reads the same
    // picture hash, while the second reuses its old embedded picture.
    rig.put("Other/02.flac", "b.flac");
    rig.scan();
    fs::write(rig.root().join("Other/front.png"), &png).unwrap();
    fs::write(
        rig.root().join("cover.png"),
        picture(20, 20, ImageFormat::Png),
    )
    .unwrap();
    let summary = rig.scan();
    assert_eq!((summary.changed, summary.bytes_read), (2, 0));
    assert_eq!(
        rig.rows("SELECT width FROM image ORDER BY width"),
        ["20", "400"]
    );
}
