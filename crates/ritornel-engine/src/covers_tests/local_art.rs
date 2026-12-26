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
    let mut block = 3_u32.to_be_bytes().to_vec();
    block.extend(9_u32.to_be_bytes());
    block.extend(b"image/png");
    for value in [0, 600, 600, 24, 0, bytes.len() as u32] {
        block.extend(value.to_be_bytes());
    }
    block.extend(bytes);
    let mut header = (block.len() as u32).to_be_bytes();
    header[0] = 6;
    flac.splice(42..42, header.into_iter().chain(block));
    flac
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

#[test]
fn rescan_rechecks_unverified_tag_dimensions_once() {
    let mut rig = Rig::new();
    let path = "song.flac";
    let png = picture(400, 400, ImageFormat::Png);
    fs::write(rig.root().join(path), with_front(&png[..33])).unwrap();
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
