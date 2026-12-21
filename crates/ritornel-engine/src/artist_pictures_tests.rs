//! A picture folder of invented portraits, imported for a scanned library:
//! matched by ID and by name, served in place, and dropped when the folder
//! no longer chooses them.

use std::path::Path;
use std::sync::{Arc, Mutex};

use ritornel_contract::{ArtistRow, Id, ListParams};
use ritornel_store::{InvalidationSet, WriteScope};

use crate::artist_pictures::ImagesImported;
use crate::covers::Covers;
use crate::platform::{link_file, link_folder, set_listable};
use crate::scan_tests::Rig;
use crate::testing::Scratch;
use crate::{Command, Error, Fingerprint, WriteRequest};

/// The ID `a.flac` gives its artist, Moss Arcade.
const MOSS_ARCADE: &str = "12121212-3434-4565-8787-909090909090";

/// A JPEG of one colour.
fn jpeg(width: u32, height: u32, rgb: [u8; 3]) -> Vec<u8> {
    let image = image::RgbImage::from_pixel(width, height, image::Rgb(rgb));
    let mut bytes = Vec::new();
    image::codecs::jpeg::JpegEncoder::new(&mut bytes)
        .encode_image(&image)
        .unwrap();
    bytes
}

/// Writes an artist's folder: a portrait and a manifest that chooses it.
fn portrait(folder: &Path, dir: &str, file: &str, bytes: &[u8]) {
    let dir = folder.join(dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(file), bytes).unwrap();
    let manifest = serde_json::json!({
        "format": 1,
        "artist": { "name": "invented", "unknown": "ignored" },
        "files": [{ "file": file, "kind": "portrait", "source": "owner" }],
        "chosen": {
            "portrait": { "file": file, "by": "owner", "at": "2026-01-01", "why": "test" },
            "wide": { "file": "absent.jpg", "by": "rule:v1" }
        },
        "a field from a later format": true
    });
    std::fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();
}

/// A library of two artists, Moss Arcade with an ID and Various Artists with
/// none, and an empty picture folder that is a root of the server.
fn rig() -> (Rig, Scratch) {
    let mut rig = Rig::new();
    rig.put("Moss Arcade/Tin Weather/02.flac", "a.flac");
    rig.put("Various Artists/Night Drives/07.flac", "b.compilation.flac");
    rig.scan();
    let folder = Scratch::new();
    std::fs::write(
        folder.path().join("index.json"),
        r#"{"format": 1, "artists": []}"#,
    )
    .unwrap();
    rig.server
        .add_root("artists", folder.path().to_str().unwrap())
        .unwrap();
    (rig, folder)
}

fn import(rig: &Rig, folder: &Path, key: u8) -> Result<ImagesImported, Error> {
    import_checked(
        rig,
        &crate::artist_pictures::check_picture_folder(folder)?,
        key,
    )
}

fn import_checked(
    rig: &Rig,
    folder: &crate::artist_pictures::ImageFolder,
    key: u8,
) -> Result<ImagesImported, Error> {
    let request = WriteRequest {
        method: "images.import",
        command: Some(Command {
            id: Id::from_bytes([key; 16]),
            fingerprint: Fingerprint::of("test", &[key]),
        }),
        client: None,
    };
    let slot = Arc::new(Mutex::new(ImagesImported::default()));
    let kept = Arc::clone(&slot);
    rig.library
        .import_artist_pictures(request, "artists", folder, move |counts, _| {
            *kept.lock().unwrap() = *counts;
            String::new()
        })?;
    Ok(*slot.lock().unwrap())
}

fn artists(rig: &Rig) -> Vec<ArtistRow> {
    rig.library
        .list_artists(&ListParams::default())
        .unwrap()
        .items
}

fn named<'a>(rows: &'a [ArtistRow], name: &str) -> &'a ArtistRow {
    rows.iter()
        .find(|row| row.name.as_deref() == Some(name))
        .unwrap()
}

#[test]
fn portraits_are_matched_by_id_and_by_name_and_drawn_in_place_of_covers() {
    let (rig, folder) = rig();
    let before = artists(&rig);
    let cover = named(&before, "Moss Arcade").image_id;
    assert!(cover.is_some());
    assert!(!named(&before, "Moss Arcade").portrait);

    portrait(
        folder.path(),
        MOSS_ARCADE,
        "portrait.jpg",
        &jpeg(30, 30, [200, 40, 40]),
    );
    portrait(
        folder.path(),
        "by-name/Various Artists",
        "me.jpg",
        &jpeg(20, 20, [40, 40, 200]),
    );
    // An artist with an ID is never found by name.
    portrait(
        folder.path(),
        "by-name/Moss Arcade",
        "wrong.jpg",
        &jpeg(10, 10, [0, 0, 0]),
    );
    let counts = import(&rig, folder.path(), 0xa1).unwrap();
    assert_eq!(
        counts,
        ImagesImported {
            artists: 2,
            by_mbid: 1,
            by_name: 1,
            without: 0,
            unreadable: 0,
            dropped: 0,
            ambiguous: 0,
        }
    );
    let after = artists(&rig);
    let moss = named(&after, "Moss Arcade");
    assert!(moss.portrait);
    assert_ne!(moss.image_id, cover);
    assert!(named(&after, "Various Artists").portrait);
    assert_eq!(
        rig.rows("SELECT matched_by, path, source, chosen_by FROM artist_image ORDER BY id"),
        [
            format!("mbid|{MOSS_ARCADE}/portrait.jpg|owner|owner"),
            "name|by-name/Various Artists/me.jpg|owner|owner".to_owned(),
        ]
    );

    // It is served from the folder at a cover's sizes, with its colour.
    let cache = Scratch::new();
    let covers = Covers::new(cache.path()).unwrap();
    let art = moss.image_id.unwrap();
    let rendered = covers
        .render(&rig.library, &rig.server, art.into(), 64)
        .unwrap();
    let decoded = image::load_from_memory(&rendered.bytes).unwrap();
    assert_eq!((decoded.width(), decoded.height()), (30, 30));
    let color = covers
        .color(&rig.library, &rig.server, art.into())
        .unwrap()
        .unwrap();
    assert!(color.hue < 10 || color.hue > 350, "{color:?}");
}

#[test]
fn a_refresh_writes_only_what_the_folder_changed() {
    let (rig, folder) = rig();
    import(&rig, folder.path(), 0xa1).unwrap();
    assert_eq!(rig.library.picture_folders().unwrap(), ["artists"]);
    let checked = crate::artist_pictures::check_picture_folder(folder.path()).unwrap();
    let refresh = || {
        let request = WriteRequest {
            method: "images.refresh",
            command: None,
            client: None,
        };
        rig.library
            .refresh_artist_pictures(request, "artists", &checked)
            .unwrap()
    };
    // Nothing changed: nothing is written, and no revision is taken.
    let revision = rig.library.meta().unwrap().revision;
    assert_eq!(refresh(), None);
    assert_eq!(rig.library.meta().unwrap().revision, revision);

    portrait(
        folder.path(),
        MOSS_ARCADE,
        "portrait.jpg",
        &jpeg(30, 30, [200, 40, 40]),
    );
    let added = refresh().unwrap();
    assert_eq!((added.by_mbid, added.dropped), (1, 0));
    assert_eq!(rig.library.meta().unwrap().revision, revision + 1);
    assert!(named(&artists(&rig), "Moss Arcade").portrait);
    assert_eq!(refresh(), None);

    // A portrait no longer chosen is a change too.
    std::fs::remove_dir_all(folder.path().join(MOSS_ARCADE)).unwrap();
    assert_eq!(refresh().unwrap().dropped, 1);
}

#[test]
fn import_artist_pictures_stores_portrait_color_inline() {
    let (rig, folder) = rig();
    let red = jpeg(30, 30, [210, 35, 35]);
    let expected = crate::covers::color_of_bytes(&red).unwrap().unwrap();
    portrait(folder.path(), MOSS_ARCADE, "portrait.jpg", &red);
    import(&rig, folder.path(), 0xa1).unwrap();
    let stored: Vec<Option<i64>> = rig
        .library
        .read(|db| {
            let mut stmt = db.prepare(
                "SELECT p.dominant_color FROM artist_image ap
                 JOIN image p ON p.id = ap.image_id",
            )?;
            let rows = stmt.query_map([], |row| row.get(0))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap();
    assert_eq!(stored, vec![Some(crate::covers::pack_color(expected))]);
}

#[test]
fn a_refresh_commits_missing_portrait_color_silently() {
    let (rig, folder) = rig();
    let red = jpeg(30, 30, [210, 35, 35]);
    let expected = crate::covers::color_of_bytes(&red).unwrap().unwrap();
    portrait(folder.path(), MOSS_ARCADE, "portrait.jpg", &red);
    import(&rig, folder.path(), 0xa1).unwrap();

    // Clear the portrait's stored colour to mimic a pre-existing library whose
    // picture folder was offline at startup and later refreshed unchanged.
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
    let catalog_revs = || -> (i64, i64) {
        rig.library
            .read(|db| {
                Ok(db.query_row(
                    "SELECT catalog_revision, projected_catalog_revision FROM library_meta",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?)
            })
            .unwrap()
    };
    let catalog_before = catalog_revs();
    let told = crate::testing::told(&rig.library);
    let checked = crate::artist_pictures::check_picture_folder(folder.path()).unwrap();
    let request = WriteRequest {
        method: "images.refresh",
        command: None,
        client: None,
    };
    let refreshed = rig
        .library
        .refresh_artist_pictures(request, "artists", &checked)
        .unwrap();
    assert!(refreshed.is_some());

    // The colour is stored without advancing the catalogue watermark or
    // emitting any library invalidation event.
    let stored: Option<i64> = rig
        .library
        .read(|db| {
            Ok(db.query_row(
                "SELECT p.dominant_color FROM artist_image ap
                 JOIN image p ON p.id = ap.image_id",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(stored, Some(crate::covers::pack_color(expected)));
    assert_eq!(catalog_revs(), catalog_before);
    assert_eq!(told.since(), [("images.refresh", vec![])]);
}

#[test]
fn an_import_again_changes_nothing_and_a_portrait_no_longer_chosen_is_dropped() {
    let (rig, folder) = rig();
    portrait(
        folder.path(),
        MOSS_ARCADE,
        "portrait.jpg",
        &jpeg(30, 30, [200, 40, 40]),
    );
    import(&rig, folder.path(), 0xa1).unwrap();
    let rows = "SELECT artist_id, image_id, rev FROM artist_image ORDER BY id";
    let first = rig.rows(rows);
    assert_eq!(first.len(), 1);
    let again = import(&rig, folder.path(), 0xa2).unwrap();
    assert_eq!((again.by_mbid, again.dropped), (1, 0));
    assert_eq!(rig.rows(rows), first);

    // A picture replaced under the same name is another picture.
    portrait(
        folder.path(),
        MOSS_ARCADE,
        "portrait.jpg",
        &jpeg(30, 30, [40, 200, 40]),
    );
    import(&rig, folder.path(), 0xa3).unwrap();
    assert_ne!(rig.rows(rows), first);

    // The manifest chooses none: the portrait goes, and the cover is back.
    std::fs::write(
        folder.path().join(MOSS_ARCADE).join("manifest.json"),
        r#"{"format": 1, "files": [], "chosen": {}}"#,
    )
    .unwrap();
    let counts = import(&rig, folder.path(), 0xa4).unwrap();
    assert_eq!((counts.by_mbid, counts.without, counts.dropped), (0, 2, 1));
    assert!(rig.rows(rows).is_empty());
    let moss = artists(&rig);
    let moss = named(&moss, "Moss Arcade");
    assert!(!moss.portrait && moss.image_id.is_some());
}

#[test]
fn the_folders_are_listed_with_their_portraits_and_the_last_import() {
    let (rig, folder) = rig();
    assert_eq!(
        rig.library.picture_folders_and_last_import().unwrap(),
        (Vec::new(), None)
    );
    portrait(
        folder.path(),
        MOSS_ARCADE,
        "portrait.jpg",
        &jpeg(30, 30, [200, 40, 40]),
    );
    import(&rig, folder.path(), 0xa1).unwrap();
    let (folders, last) = rig.library.picture_folders_and_last_import().unwrap();
    assert_eq!(
        folders,
        [crate::artist_pictures::KnownPictureFolder {
            name: "artists".to_owned(),
            on_this_server: true,
            portraits: 1,
        }]
    );
    // The receipt this test's import stores is empty.
    let last = last.unwrap();
    assert!(last.at_ms > 0);
    assert_eq!(last.result_json.as_deref(), Some(""));

    // The folder no longer chooses the portrait, and is imported again on
    // its own: that is the last import now, and it keeps no receipt.
    std::fs::remove_dir_all(folder.path().join(MOSS_ARCADE)).unwrap();
    let checked = crate::artist_pictures::check_picture_folder(folder.path()).unwrap();
    let request = WriteRequest {
        method: "images.refresh",
        command: None,
        client: None,
    };
    let refreshed = rig
        .library
        .refresh_artist_pictures(request, "artists", &checked)
        .unwrap();
    assert_eq!(refreshed.map(|counts| counts.dropped), Some(1));
    let (_, last) = rig.library.picture_folders_and_last_import().unwrap();
    assert_eq!(last.unwrap().result_json, None);
}

#[test]
fn a_portrait_that_cannot_be_read_is_counted_and_a_folder_of_another_kind_refused() {
    let (rig, folder) = rig();
    portrait(folder.path(), MOSS_ARCADE, "portrait.jpg", b"not an image");
    // A manifest may not reach out of its folder.
    let dir = folder.path().join("by-name/Various Artists");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("manifest.json"),
        r#"{"format": 1, "chosen": {"portrait": {"file": "../../index.json"}}}"#,
    )
    .unwrap();
    let counts = import(&rig, folder.path(), 0xa1).unwrap();
    assert_eq!((counts.unreadable, counts.without), (2, 2));

    let elsewhere = Scratch::new();
    assert!(matches!(
        import(&rig, elsewhere.path(), 0xa2),
        Err(Error::Invalid(_))
    ));
}

/// Runs an import on a thread of its own, and fails rather than waits if
/// it has not finished in ten seconds.
fn import_within(rig: Rig, folder: std::path::PathBuf, key: u8) -> (Rig, ImagesImported) {
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let counts = import(&rig, &folder, key).unwrap();
        let _ = done.send((rig, counts));
    });
    finished
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the import waited")
}

fn fifo(path: &Path) {
    let made = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .unwrap();
    assert!(made.success());
}

#[test]
fn a_manifest_too_large_is_unreadable() {
    let (rig, folder) = rig();
    // A manifest larger than any manifest is.
    let named = folder.path().join("by-name/Various Artists");
    std::fs::create_dir_all(&named).unwrap();
    let mut huge = br#"{"format": 1, "chosen": {}, "padding": ""#.to_vec();
    huge.resize(crate::artist_pictures::MANIFEST_CAP as usize + 10, b' ');
    huge.extend_from_slice(br#""}"#);
    std::fs::write(named.join("manifest.json"), huge).unwrap();
    let (_, counts) = import_within(rig, folder.path().to_path_buf(), 0xa0);
    assert_eq!(
        (counts.unreadable, counts.by_mbid, counts.by_name),
        (1, 0, 0)
    );
}

#[test]
#[cfg_attr(
    windows,
    ignore = "Windows has no named pipe that can stand in a folder: its pipes live only in the system's pipe namespace, so there is none here to wait on"
)]
fn a_pipe_is_unreadable_and_never_waited_on() {
    let (rig, folder) = rig();
    // A portrait that is a named pipe, which a plain read would wait on.
    let dir = folder.path().join(MOSS_ARCADE);
    portrait(
        folder.path(),
        MOSS_ARCADE,
        "portrait.jpg",
        &jpeg(8, 8, [1, 2, 3]),
    );
    std::fs::remove_file(dir.join("portrait.jpg")).unwrap();
    fifo(&dir.join("portrait.jpg"));
    let (rig, counts) = import_within(rig, folder.path().to_path_buf(), 0xa1);
    assert_eq!(
        (counts.unreadable, counts.by_mbid, counts.by_name),
        (1, 0, 0)
    );

    // A portrait served is read the same way: one replaced by a pipe since
    // the import is not there.
    std::fs::remove_file(dir.join("portrait.jpg")).unwrap();
    portrait(
        folder.path(),
        MOSS_ARCADE,
        "portrait.jpg",
        &jpeg(8, 8, [1, 2, 3]),
    );
    let (rig, counts) = import_within(rig, folder.path().to_path_buf(), 0xa2);
    assert_eq!(counts.by_mbid, 1);
    let art = named_art(&rig, "Moss Arcade");
    std::fs::remove_file(dir.join("portrait.jpg")).unwrap();
    fifo(&dir.join("portrait.jpg"));
    let cache = Scratch::new();
    let covers = Covers::new(cache.path()).unwrap();
    let (served, answered) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = served.send(matches!(
            covers.render(&rig.library, &rig.server, art, 64),
            Err(crate::covers::CoverError::NotFound)
        ));
    });
    assert!(
        answered
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("serving waited")
    );
}

fn named_art(rig: &Rig, name: &str) -> Id {
    let rows = artists(rig);
    let artist = named(&rows, name);
    assert!(artist.portrait, "{name}");
    artist.image_id.unwrap().into()
}

#[test]
fn a_link_out_of_the_folder_is_not_followed_on_import_or_when_served() {
    let (rig, folder) = rig();
    let outside = Scratch::new();
    let picture = jpeg(8, 8, [200, 10, 10]);
    std::fs::write(outside.path().join("elsewhere.jpg"), &picture).unwrap();
    // A portrait that links to a file outside the folder.
    portrait(folder.path(), MOSS_ARCADE, "portrait.jpg", &picture);
    let dir = folder.path().join(MOSS_ARCADE);
    std::fs::remove_file(dir.join("portrait.jpg")).unwrap();
    link_file(
        &outside.path().join("elsewhere.jpg"),
        &dir.join("portrait.jpg"),
    );
    // An artist's folder that is a link to a folder outside.
    let away = outside.path().join("away");
    portrait(outside.path(), "away", "me.jpg", &picture);
    std::fs::create_dir_all(folder.path().join("by-name")).unwrap();
    link_folder(&away, &folder.path().join("by-name/Various Artists"));
    let counts = import(&rig, folder.path(), 0xa1).unwrap();
    assert_eq!(
        (counts.unreadable, counts.by_mbid, counts.by_name),
        (2, 0, 0)
    );

    // Imported as a file, then made a link with the same bytes: not served.
    std::fs::remove_file(dir.join("portrait.jpg")).unwrap();
    std::fs::write(dir.join("portrait.jpg"), &picture).unwrap();
    assert_eq!(import(&rig, folder.path(), 0xa2).unwrap().by_mbid, 1);
    let art = named_art(&rig, "Moss Arcade");
    std::fs::remove_file(dir.join("portrait.jpg")).unwrap();
    link_file(
        &outside.path().join("elsewhere.jpg"),
        &dir.join("portrait.jpg"),
    );
    let cache = Scratch::new();
    let covers = Covers::new(cache.path()).unwrap();
    assert!(matches!(
        covers.render(&rig.library, &rig.server, art, 64),
        Err(crate::covers::CoverError::NotFound)
    ));
}

/// Gives the library a second artist with no ID, `Collision:A`, on the
/// compilation beside Various Artists, renamed `Collision/A`: two names
/// the folder makes the same.
fn collide(rig: &Rig) {
    rig.library
        .write(
            WriteRequest {
                method: "test.write",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            |write| {
                write.connection().execute_batch(
                    "UPDATE artist SET display_name = 'Collision/A' WHERE display_name = 'Various Artists';
                     INSERT INTO entity (id, kind, public_uuid, rev)
                     VALUES (900, 'artist', X'90009000900090009000900090009000', 1);
                     INSERT INTO artist (id, public_uuid, display_name, listed, rev)
                     VALUES (900, X'90009000900090009000900090009000', 'Collision:A', 1, 1);
                     INSERT INTO artist_credit_name (artist_credit_id, position, artist_id, credited_name, rev)
                     SELECT display_artist_credit_id, 1, 900, 'Collision:A', 1
                     FROM release WHERE display_title = 'Night Drives';",
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
}

/// A manifest for `by-name/<dir>` that names its artist.
fn named_portrait(folder: &Path, dir: &str, name: Option<&str>) {
    portrait(folder, dir, "me.jpg", &jpeg(8, 8, [9, 9, 9]));
    let manifest = serde_json::json!({
        "format": 1,
        "artist": { "name": name },
        "chosen": { "portrait": { "file": "me.jpg" } }
    });
    std::fs::write(folder.join(dir).join("manifest.json"), manifest.to_string()).unwrap();
}

#[test]
fn two_names_made_the_same_take_a_portrait_only_where_its_manifest_names_one() {
    let (rig, folder) = rig();
    collide(&rig);
    // The manifest names neither: neither takes it, and both are counted.
    named_portrait(folder.path(), "by-name/Collision_A", Some("Somebody Else"));
    let counts = import(&rig, folder.path(), 0xa1).unwrap();
    assert_eq!((counts.by_name, counts.ambiguous), (0, 2));
    assert!(artists(&rig).iter().filter(|row| row.portrait).count() == 0);

    // It names one of them exactly: that one takes it.
    named_portrait(folder.path(), "by-name/Collision_A", Some("Collision:A"));
    let counts = import(&rig, folder.path(), 0xa2).unwrap();
    assert_eq!((counts.by_name, counts.ambiguous), (1, 1));
    let rows = artists(&rig);
    assert!(named(&rows, "Collision:A").portrait);
    assert!(!named(&rows, "Collision/A").portrait);
}

#[test]
fn nfd_portrait_folder_is_found_on_normalization_sensitive_host() {
    let (rig, folder) = rig();
    rig.library
        .write(
            WriteRequest {
                method: "test.write",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            |write| {
                write.connection().execute(
                    "UPDATE artist SET display_name = 'Caf\u{00e9}' \
                     WHERE display_name = 'Various Artists'",
                    [],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    // Write the portrait folder using NFD while the artist in the library is NFC.
    portrait(
        folder.path(),
        "by-name/Cafe\u{0301}",
        "me.jpg",
        &jpeg(8, 8, [4, 5, 6]),
    );
    let counts = import(&rig, folder.path(), 0xa3).unwrap();
    assert_eq!(counts.by_name, 1);
    assert!(named(&artists(&rig), "Caf\u{00e9}").portrait);
}

#[test]
fn case_folding_collisions_require_exact_manifest_artist_name() {
    let (rig, folder) = rig();
    rig.library
        .write(
            WriteRequest {
                method: "test.write",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            |write| {
                write.connection().execute_batch(
                    "UPDATE artist SET display_name = 'Борис'
                       WHERE display_name = 'Various Artists';
                     INSERT INTO entity (id, kind, public_uuid, rev)
                     VALUES (901, 'artist', X'91009100910091009100910091009100', 1);
                     INSERT INTO artist (id, public_uuid, display_name, listed, rev)
                     VALUES (901, X'91009100910091009100910091009100', 'БОРИС', 1, 1);
                     INSERT INTO artist_credit_name
                       (artist_credit_id, position, artist_id, credited_name, rev)
                     SELECT display_artist_credit_id, 1, 901, 'БОРИС', 1
                     FROM release WHERE display_title = 'Night Drives';",
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    // Write an unrelated manifest to both spellings so this assertion holds on
    // both case-sensitive (Linux) and case-insensitive (macOS/Windows) volumes.
    named_portrait(folder.path(), "by-name/Борис", Some("Somebody Else"));
    named_portrait(folder.path(), "by-name/БОРИС", Some("Somebody Else"));
    let counts = import(&rig, folder.path(), 0xa4).unwrap();
    assert_eq!((counts.by_name, counts.ambiguous), (0, 2));

    // When `by-name/Борис` names `"Борис"`, only `"Борис"` gets it.
    named_portrait(folder.path(), "by-name/Борис", Some("Борис"));
    let counts = import(&rig, folder.path(), 0xa5).unwrap();
    assert_eq!((counts.by_name, counts.ambiguous), (1, 1));
    let rows = artists(&rig);
    assert!(named(&rows, "Борис").portrait);
    assert!(!named(&rows, "БОРИС").portrait);
}

#[test]
fn nfd_fallback_does_not_override_explicit_nfc_removal() {
    let (rig, folder) = rig();
    rig.library
        .write(
            WriteRequest {
                method: "test.write",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            |write| {
                write.connection().execute(
                    "UPDATE artist SET display_name = 'Caf\u{00e9}' \
                     WHERE display_name = 'Various Artists'",
                    [],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    // Write a portrait in the NFD directory, then explicitly choose no
    // portrait in the NFC directory. On normalization-sensitive Linux both
    // directories coexist and the NFC removal must win; on normalization-
    // insensitive volumes the NFC write overwrites the same directory.
    portrait(
        folder.path(),
        "by-name/Cafe\u{0301}",
        "old.jpg",
        &jpeg(8, 8, [4, 5, 6]),
    );
    let nfc_dir = folder.path().join("by-name/Caf\u{00e9}");
    std::fs::create_dir_all(&nfc_dir).unwrap();
    std::fs::write(
        nfc_dir.join("manifest.json"),
        serde_json::json!({ "format": 1, "chosen": {} }).to_string(),
    )
    .unwrap();
    let counts = import(&rig, folder.path(), 0xa6).unwrap();
    assert_eq!(counts.by_name, 0);
    assert!(!named(&artists(&rig), "Caf\u{00e9}").portrait);
}

#[test]
fn ambiguous_collision_refresh_preserves_existing_portrait_mapping() {
    let (rig, folder) = rig();
    rig.library
        .write(
            WriteRequest {
                method: "test.write",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            |write| {
                write.connection().execute(
                    "UPDATE artist SET display_name = 'Борис' \
                     WHERE display_name = 'Various Artists'",
                    [],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    // Import a portrait for `"Борис"` before any colliding artist exists.
    named_portrait(folder.path(), "by-name/Борис", None);
    let first = import(&rig, folder.path(), 0xa7).unwrap();
    assert_eq!(first.by_name, 1);
    assert!(named(&artists(&rig), "Борис").portrait);

    // Add `"БОРИС"` and refresh with an unverified manifest: `"Борис"` keeps
    // its existing portrait and `"БОРИС"` receives none.
    rig.library
        .write(
            WriteRequest {
                method: "test.write",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            |write| {
                write.connection().execute_batch(
                    "INSERT INTO entity (id, kind, public_uuid, rev)
                     VALUES (902, 'artist', X'92009200920092009200920092009200', 1);
                     INSERT INTO artist (id, public_uuid, display_name, listed, rev)
                     VALUES (902, X'92009200920092009200920092009200', 'БОРИС', 1, 1);
                     INSERT INTO artist_credit_name
                       (artist_credit_id, position, artist_id, credited_name, rev)
                     SELECT display_artist_credit_id, 1, 902, 'БОРИС', 1
                     FROM release WHERE display_title = 'Night Drives';",
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    // Also write the uppercase spelling with no artist name so both spellings
    // exist on case-sensitive volumes (matching case-insensitive behavior).
    named_portrait(folder.path(), "by-name/БОРИС", None);
    let refreshed = import(&rig, folder.path(), 0xa8).unwrap();
    assert_eq!(
        (refreshed.by_name, refreshed.ambiguous, refreshed.dropped),
        (0, 2, 0)
    );
    let rows = artists(&rig);
    assert!(named(&rows, "Борис").portrait);
    assert!(!named(&rows, "БОРИС").portrait);
}

#[test]
fn empty_manifest_on_colliding_folder_requires_ownership_before_dropping() {
    let (rig, folder) = rig();
    rig.library
        .write(
            WriteRequest {
                method: "test.write",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            |write| {
                write.connection().execute(
                    "UPDATE artist SET display_name = 'Collision/A' \
                     WHERE display_name = 'Various Artists'",
                    [],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    // Both `Collision/A` and `Collision:A` map to `by-name/Collision_A`.
    // Import a portrait for `Collision/A` before `Collision:A` exists.
    named_portrait(folder.path(), "by-name/Collision_A", None);
    let first = import(&rig, folder.path(), 0xa9).unwrap();
    assert_eq!(first.by_name, 1);
    assert!(named(&artists(&rig), "Collision/A").portrait);

    rig.library
        .write(
            WriteRequest {
                method: "test.write",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            |write| {
                write.connection().execute_batch(
                    "INSERT INTO entity (id, kind, public_uuid, rev)
                     VALUES (903, 'artist', X'93009300930093009300930093009300', 1);
                     INSERT INTO artist (id, public_uuid, display_name, listed, rev)
                     VALUES (903, X'93009300930093009300930093009300', 'Collision:A', 1, 1);
                     INSERT INTO artist_credit_name
                       (artist_credit_id, position, artist_id, credited_name, rev)
                     SELECT display_artist_credit_id, 1, 903, 'Collision:A', 1
                     FROM release WHERE display_title = 'Night Drives';",
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    // An empty manifest naming `Collision:A` must not drop `Collision/A`'s
    // existing portrait mapping.
    let shared_dir = folder.path().join("by-name/Collision_A");
    std::fs::write(
        shared_dir.join("manifest.json"),
        serde_json::json!({
            "format": 1,
            "artist": { "name": "Collision:A" },
            "chosen": {}
        })
        .to_string(),
    )
    .unwrap();
    let other_empty = import(&rig, folder.path(), 0xaa).unwrap();
    assert_eq!(other_empty.dropped, 0);
    let rows = artists(&rig);
    assert!(named(&rows, "Collision/A").portrait);
    assert!(!named(&rows, "Collision:A").portrait);

    // An empty manifest naming `Collision/A` owns its mapping and drops it.
    std::fs::write(
        shared_dir.join("manifest.json"),
        serde_json::json!({
            "format": 1,
            "artist": { "name": "Collision/A" },
            "chosen": {}
        })
        .to_string(),
    )
    .unwrap();
    let owner_empty = import(&rig, folder.path(), 0xab).unwrap();
    assert_eq!(owner_empty.dropped, 1);
    assert!(!named(&artists(&rig), "Collision/A").portrait);
}

#[test]
fn a_folder_checked_is_imported_even_if_its_index_goes_meanwhile() {
    let (rig, folder) = rig();
    portrait(
        folder.path(),
        MOSS_ARCADE,
        "portrait.jpg",
        &jpeg(8, 8, [1, 2, 3]),
    );
    // The server checks the folder, then records its root; the index can
    // go between. The import must not refuse a folder already accepted.
    let checked = crate::artist_pictures::check_picture_folder(folder.path()).unwrap();
    std::fs::remove_file(folder.path().join("index.json")).unwrap();
    let counts = import_checked(&rig, &checked, 0xa1).unwrap();
    assert_eq!(counts.by_mbid, 1);
}

#[test]
fn a_picture_disk_that_goes_away_mid_import_drops_no_portrait() {
    let (rig, folder) = rig();
    portrait(
        folder.path(),
        MOSS_ARCADE,
        "portrait.jpg",
        &jpeg(30, 30, [200, 40, 40]),
    );
    import(&rig, folder.path(), 0xa1).unwrap();
    let rows = "SELECT artist_id, image_id, path FROM artist_image ORDER BY id";
    let (held, revision) = (rig.rows(rows), rig.library.meta().unwrap().revision);
    assert_eq!(held.len(), 1);
    let refresh = |checked: &crate::artist_pictures::ImageFolder| {
        let request = WriteRequest {
            method: "images.refresh",
            command: None,
            client: None,
        };
        rig.library
            .refresh_artist_pictures(request, "artists", checked)
    };

    // Checked, then unmounted before its artists are read: gone, or gone
    // with an empty mount point left at its path.
    let away = Scratch::new();
    let moved = away.path().join("unmounted");
    for mount_point_left in [false, true] {
        let checked = crate::artist_pictures::check_picture_folder(folder.path()).unwrap();
        std::fs::rename(folder.path(), &moved).unwrap();
        if mount_point_left {
            std::fs::create_dir(folder.path()).unwrap();
        }
        let refused = refresh(&checked);
        assert!(
            matches!(&refused, Err(Error::RootOffline { .. })),
            "{refused:?}"
        );
        let refused = import_checked(&rig, &checked, 0xa2);
        assert!(
            matches!(&refused, Err(Error::RootOffline { .. })),
            "{refused:?}"
        );
        assert_eq!(rig.rows(rows), held);
        assert_eq!(rig.library.meta().unwrap().revision, revision);
        if mount_point_left {
            std::fs::remove_dir(folder.path()).unwrap();
        }
        std::fs::rename(&moved, folder.path()).unwrap();
    }

    // An artist's folder the system will not read is kept as it was. A
    // process that may read anything cannot be shown this.
    let dir = folder.path().join(MOSS_ARCADE);
    set_listable(&dir, false);
    if std::fs::read_dir(&dir).is_err() {
        let checked = crate::artist_pictures::check_picture_folder(folder.path()).unwrap();
        assert_eq!(refresh(&checked).unwrap(), None);
        let counts = import(&rig, folder.path(), 0xa3).unwrap();
        assert_eq!((counts.unreadable, counts.dropped), (1, 0));
        assert_eq!(rig.rows(rows), held);
    }
    set_listable(&dir, true);

    // Read, and no longer chosen: dropped.
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(import(&rig, folder.path(), 0xa4).unwrap().dropped, 1);
    assert!(rig.rows(rows).is_empty());
}

#[test]
fn artist_portraits_by_name_returns_unique_portraits_and_drops_collisions() {
    let (rig, folder) = rig();
    portrait(
        folder.path(),
        MOSS_ARCADE,
        "face.jpg",
        &jpeg(16, 16, [10, 20, 30]),
    );
    assert_eq!(import(&rig, folder.path(), 0xb1).unwrap().by_mbid, 1);
    let moss = artists(&rig)
        .into_iter()
        .find(|artist| artist.name.as_deref() == Some("Moss Arcade"))
        .expect("Moss Arcade artist row");
    assert!(moss.portrait);
    let expected = Id::from(moss.image_id.expect("Moss Arcade portrait imported"));

    let portraits = rig.library.artist_portraits_by_name().unwrap();
    assert_eq!(
        portraits.get("Moss Arcade"),
        Some(&expected),
        "unique artist gets its exact portrait ID"
    );
    assert!(
        !portraits.contains_key("Various Artists"),
        "artist without portrait is omitted"
    );

    // Adding a second canonical artist with the exact same display name drops
    // the portrait rather than picking the wrong face.
    rig.library
        .write(
            WriteRequest {
                method: "test",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            |write| {
                write.connection().execute(
                    "INSERT INTO entity (id, kind, public_uuid, rev)
                     VALUES (999, 'artist', X'99999999999999999999999999999999', ?1)",
                    [write.rev()],
                )?;
                write.connection().execute(
                    "INSERT INTO artist (id, public_uuid, display_name, rev)
                     VALUES (999, X'99999999999999999999999999999999', 'Moss Arcade', ?1)",
                    [write.rev()],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    let after = rig.library.artist_portraits_by_name().unwrap();
    assert!(
        !after.contains_key("Moss Arcade"),
        "ambiguous display name is omitted so callers fall back to album art"
    );
}

#[test]
fn portrait_import_advances_projected_catalog_revision() {
    let (rig, folder) = rig();
    let before = rig
        .library
        .list_artists(&ListParams::default())
        .unwrap()
        .catalog_revision;
    portrait(
        folder.path(),
        MOSS_ARCADE,
        "face.jpg",
        &jpeg(16, 16, [10, 20, 30]),
    );
    assert_eq!(import(&rig, folder.path(), 0xb1).unwrap().by_mbid, 1);
    let after = rig
        .library
        .list_artists(&ListParams::default())
        .unwrap()
        .catalog_revision;
    assert!(after > before);
}

#[test]
fn portrait_import_preserves_pending_catalog_projection_lag() {
    let (rig, folder) = rig();
    let initial_proj: i64 = rig
        .library
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT projected_catalog_revision FROM library_meta WHERE id = 1",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    // Simulate a prior metadata/scan write that left catalog_revision ahead of
    // projected_catalog_revision.
    let lagged_cat = rig
        .library
        .write(
            WriteRequest {
                method: "test.lag",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            |write| {
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap()
        .catalog_revision;
    assert!(lagged_cat > initial_proj);

    portrait(
        folder.path(),
        MOSS_ARCADE,
        "face.jpg",
        &jpeg(16, 16, [10, 20, 30]),
    );
    assert_eq!(import(&rig, folder.path(), 0xb2).unwrap().by_mbid, 1);

    let (cat_after, proj_after): (i64, i64) = rig
        .library
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT catalog_revision, projected_catalog_revision
                 FROM library_meta WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .unwrap();
    assert!(cat_after > lagged_cat);
    assert_eq!(
        proj_after, initial_proj,
        "portrait write must not mark a lagged catalog projection caught up"
    );

    // While catalog projection stays behind, visible list stamps and commit
    // notifications stay pinned at `projected_catalog_revision` so pending lag
    // is never masked, then advance once projection catches up.
    let list_during_lag = rig
        .library
        .list_artists(&ListParams::default())
        .unwrap()
        .catalog_revision;
    assert_eq!(list_during_lag, initial_proj as u64);

    let committed = Arc::new(Mutex::new(Vec::new()));
    let hook_slot = Arc::clone(&committed);
    rig.library.on_commit(Arc::new(move |ev| {
        hook_slot.lock().unwrap().push(ev);
    }));
    portrait(
        folder.path(),
        MOSS_ARCADE,
        "face2.jpg",
        &jpeg(16, 16, [40, 50, 60]),
    );
    assert_eq!(import(&rig, folder.path(), 0xb3).unwrap().by_mbid, 1);
    let event_stamp = committed.lock().unwrap()[0].projected_catalog_revision as u64;
    let list_before_resolve = rig
        .library
        .list_artists(&ListParams::default())
        .unwrap()
        .catalog_revision;
    assert_eq!(event_stamp, list_during_lag);
    assert_eq!(list_before_resolve, list_during_lag);

    rig.library
        .resolve(WriteRequest {
            method: crate::CATALOG_PROJECT_METHOD,
            command: None,
            client: None,
        })
        .unwrap();
    let project_ev = committed
        .lock()
        .unwrap()
        .iter()
        .find(|ev| ev.method == crate::CATALOG_PROJECT_METHOD)
        .copied()
        .expect("catalog.project commit");
    assert!(
        project_ev
            .touched
            .contains(crate::InvalidationSet::PORTRAITS)
    );
    assert_eq!(
        project_ev.touched.library_changes(),
        vec![ritornel_contract::LibraryChange::Metadata]
    );
    let list_after = rig
        .library
        .list_artists(&ListParams::default())
        .unwrap()
        .catalog_revision;
    assert!(list_after > cat_after as u64);
}
