//! An artist who is a redirect, through real scans: the lists, counts and pages
//! are their survivor's. See "Catalog projection and displayed metadata" in
//! docs/internals/identity.md.

use ritornel_catalog::artwork_store::ArtworkOf;
use ritornel_catalog::coverage::OwnPicture;
use ritornel_contract::{FILTER_VERSION, Filter, Id, ListParams, Predicate, SortKey};
use ritornel_domain::artwork::{ArtworkRole, OwnArt};
use ritornel_domain::library::Kind;
use ritornel_store::{InvalidationSet, WriteScope};

use crate::artist_pictures_tests::{import, jpeg, named_portrait, portrait};
use crate::credit_tests::mp3;
use crate::resolver_task_tests::projected_catalog_dump;
use crate::scan_tests::Rig;
use crate::{WriteRequest, proposal_tests};

const IRIS: &str = "00000000-0000-4000-8000-0000000000b1";

fn request(method: &'static str) -> WriteRequest {
    WriteRequest {
        method,
        command: None,
        client: None,
    }
}

/// Writes a song on an album of its own.
fn write(rig: &mut Rig, album: &str, artist: &str, album_artist: &str, id: Option<&str>) {
    let title = format!("Song of {album}");
    let mut frames = vec![
        ("TIT2", title),
        ("TALB", album.to_owned()),
        ("TPE1", artist.to_owned()),
        ("TPE2", album_artist.to_owned()),
    ];
    if let Some(id) = id {
        for tag in ["MusicBrainz Artist Id", "MusicBrainz Album Artist Id"] {
            frames.push(("TXXX", format!("{tag}\0{id}")));
        }
    }
    let frames: Vec<(&str, &str)> = frames
        .iter()
        .map(|(id, text)| (*id, text.as_str()))
        .collect();
    proposal_tests::write(rig, &format!("{album}/01.mp3"), &mp3(4, &frames));
}

/// The artist's row and ID.
fn artist(rig: &Rig, name: &str) -> (i64, Id) {
    rig.library
        .read(|db| {
            let sql = "SELECT id, public_uuid FROM artist WHERE display_name = ?1";
            let row = |row: &rusqlite::Row<'_>| Ok((row.get(0)?, Id::from_bytes(row.get(1)?)));
            Ok(db.query_row(sql, [name], row)?)
        })
        .unwrap()
}

/// Merges an artist into another, and gives the decision.
fn merge(rig: &Rig, from: i64, to: i64) -> i64 {
    let record =
        format!("{{\"entityKind\":\"artist\",\"fromEntityId\":{from},\"toEntityId\":{to}}}");
    decide(rig, "entity_merge", record, None)
}

fn decide(rig: &Rig, kind: &'static str, record: String, withdraws: Option<i64>) -> i64 {
    let scoped = request("test.decide").scoped(WriteScope::CurationOnly, InvalidationSet::NONE);
    let written = rig.library.write(scoped, move |write| {
        write.connection().execute(
            "INSERT INTO curation_decision
               (public_uuid, kind, decision_origin, actor_kind, record, withdraws_id,
                decided_at_ms, rev)
             VALUES (randomblob(16), ?1, 'actor', 'person', ?2, ?3, 2, ?4)",
            (kind, record, withdraws, write.rev()),
        )?;
        let id = write.connection().last_insert_rowid();
        write.advance_catalog_revision();
        Ok(id.to_string())
    });
    assert!(rig.library.catch_up_catalog().unwrap().projected);
    written.unwrap().result_json.parse().unwrap()
}

/// Each artist on the wall, with how many albums and songs they have.
fn wall(rig: &Rig) -> Vec<(String, u64, u64)> {
    let page = rig.library.list_artists(&ListParams::default()).unwrap();
    let rows: Vec<_> = page
        .items
        .into_iter()
        .map(|row| (row.name.unwrap(), row.album_count, row.track_count))
        .collect();
    assert_eq!(page.total, rows.len() as u64);
    rows
}

fn on_wall(name: &str, albums: u64, songs: u64) -> (String, u64, u64) {
    (name.to_owned(), albums, songs)
}

/// The titles of an artist's records, as their page lists them.
fn records(rig: &Rig, artist: Id, predicate: fn(Id) -> Predicate) -> Vec<String> {
    let params = ListParams {
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate: predicate(artist),
        }),
        sort: Some(SortKey::Discography),
        ..ListParams::default()
    };
    let page = rig.library.list_albums(&params, false).unwrap();
    assert_eq!(page.total, page.items.len() as u64);
    page.items
        .into_iter()
        .map(|row| row.title.unwrap())
        .collect()
}

fn own(artist: Id) -> Predicate {
    Predicate::ByArtist {
        artist_id: artist.into(),
    }
}

fn with_guests(artist: Id) -> Predicate {
    Predicate::WithArtist {
        artist_id: artist.into(),
    }
}

/// What incremental projections left is what a whole one makes, and a resolve asks
/// for nothing more.
#[track_caller]
fn assert_as_rebuilt(rig: &Rig) {
    assert!(rig.library.plan().unwrap().is_none());
    // A retired file's search text stays until a rebuild, and finds nothing.
    let lists = || {
        let mut dump = projected_catalog_dump(&rig.library);
        dump.retain(|(table, _)| table != "search_text");
        dump
    };
    let kept = lists();
    let request = request("library.rebuildDisplay");
    rig.library.rebuild_display(request).unwrap();
    assert_eq!(kept, lists());
}

/// An album by each of the two, and a song by the second on another's album.
fn two_trios() -> Rig {
    let mut rig = Rig::new();
    write(
        &mut rig,
        "Low Field",
        "The Moss Trio",
        "The Moss Trio",
        None,
    );
    write(&mut rig, "Tin Weather", "Moss Trio", "Moss Trio", None);
    write(&mut rig, "Harbour Nights", "Moss Trio", "Iris Vane", None);
    rig.scan();
    rig
}

#[test]
fn merged_artist_is_listed_as_survivor() {
    let rig = two_trios();
    let before = projected_catalog_dump(&rig.library);
    let ((stays, id), (goes, old_id)) = (artist(&rig, "The Moss Trio"), artist(&rig, "Moss Trio"));

    let merged = merge(&rig, goes, stays);
    let trio = on_wall("The Moss Trio", 2, 2);
    assert_eq!(wall(&rig), [on_wall("Iris Vane", 1, 1), trio.clone()]);
    for id in [id, old_id] {
        assert_eq!(records(&rig, id, own), ["Low Field", "Tin Weather"]);
        let all = ["Low Field", "Tin Weather", "Harbour Nights"];
        assert_eq!(records(&rig, id, with_guests), all);
        let page = rig.library.artist_page(id).unwrap().unwrap().artist;
        assert_eq!(
            (page.name.unwrap(), page.album_count, page.track_count),
            trio
        );
    }
    assert_eq!(
        rig.one(&format!(
            "SELECT listed, filed_name, (SELECT count(*) FROM artist_tile_shelf
                                         WHERE artist_id = {goes})
             FROM artist WHERE id = {goes}"
        )),
        "0|-|0"
    );
    // Both records are filed where the survivor is.
    assert_eq!(
        rig.rows(
            "SELECT DISTINCT filed_artist FROM release WHERE display_title <> 'Harbour Nights'"
        ),
        ["moss trio"]
    );
    assert_as_rebuilt(&rig);

    decide(&rig, "withdraw", "{}".to_owned(), Some(merged));
    assert_eq!(projected_catalog_dump(&rig.library), before);
    assert_as_rebuilt(&rig);
}

#[test]
fn chained_merges_list_the_last_survivor() {
    let rig = two_trios();
    let [vane, long, short] = ["Iris Vane", "The Moss Trio", "Moss Trio"].map(|n| artist(&rig, n));
    merge(&rig, short.0, long.0);
    merge(&rig, long.0, vane.0);
    assert_eq!(wall(&rig), [on_wall("Iris Vane", 3, 3)]);
    for (_, id) in [vane, long, short] {
        assert_eq!(records(&rig, id, own).len(), 3);
    }
    assert_as_rebuilt(&rig);

    // Merged back into the first, none of them is a survivor of the others.
    merge(&rig, vane.0, short.0);
    assert_eq!(wall(&rig).len(), 3);
    assert_as_rebuilt(&rig);
}

#[test]
fn changes_to_a_merged_artist_reach_the_survivor() {
    let rig = two_trios();
    let ((stays, id), (goes, _)) = (artist(&rig, "The Moss Trio"), artist(&rig, "Moss Trio"));
    merge(&rig, goes, stays);

    let renamed = rig.library.set_metadata_edit(
        request("library.editMetadata"),
        Kind::Artist,
        id,
        "name",
        "The Alder Three",
    );
    assert!(renamed.unwrap().projected);
    assert_eq!(wall(&rig)[0], on_wall("The Alder Three", 2, 2));
    assert_eq!(
        rig.one("SELECT filed_artist FROM release WHERE display_title = 'Tin Weather'"),
        "alder three"
    );
    assert_as_rebuilt(&rig);

    // The survivor's own file goes, and then the merged artist's.
    for (album, left) in [("Low Field", 2), ("Tin Weather", 1)] {
        let scoped = request("test.retire").scoped(WriteScope::Arbitrary, InvalidationSet::NONE);
        let retire = rig.library.write(scoped, move |write| {
            write.connection().execute(
                "UPDATE source_item SET retired_at_ms = 2, rev = ?1 WHERE provider_key LIKE ?2",
                (write.rev(), format!("{album}/%")),
            )?;
            write.advance_catalog_revision();
            Ok(String::new())
        });
        retire.unwrap();
        assert!(rig.library.catch_up_catalog().unwrap().projected);
        assert_eq!(wall(&rig).len(), left, "{album}");
        assert_as_rebuilt(&rig);
    }
}

#[test]
fn id_on_one_of_two_files_keeps_one_artist_and_their_page() {
    let mut rig = Rig::new();
    write(&mut rig, "Low Field", "Iris Vane", "Iris Vane", None);
    write(&mut rig, "Tin Weather", "Iris Vane", "Iris Vane", None);
    rig.scan();
    let (_, id) = artist(&rig, "Iris Vane");
    let iris = on_wall("Iris Vane", 2, 2);

    for tagged in [Some(IRIS), None] {
        write(&mut rig, "Low Field", "Iris Vane", "Iris Vane", tagged);
        rig.scan();
        assert_eq!(wall(&rig), std::slice::from_ref(&iris), "{tagged:?}");
        assert_eq!(records(&rig, id, own), ["Low Field", "Tin Weather"]);
        let page = rig.library.artist_page(id).unwrap().unwrap().artist;
        assert_eq!(
            (page.name.unwrap(), page.album_count, page.track_count),
            iris
        );
        let redirects = usize::from(tagged.is_some()).to_string();
        assert_eq!(rig.one("SELECT count(*) FROM entity_successor"), redirects);
        assert_as_rebuilt(&rig);
    }
}

/// The folder's portrait of the only artist, the same however it is read. None is
/// looked for online.
fn folder_portrait(rig: &Rig) -> Id {
    let library = &rig.library;
    let page = library.list_artists(&ListParams::default()).unwrap();
    let [row] = page.items.try_into().unwrap();
    assert!(row.portrait);
    let shown = row.image_id.unwrap().into();
    let by_name = library.artist_portraits_by_name().unwrap();
    assert_eq!(by_name.get("Iris Vane"), Some(&shown));
    let artists = library.covered(None).unwrap().unwrap().artists;
    assert_eq!(artists.len(), 1);
    assert_eq!(artists[0].portrait, OwnPicture::Local);
    let of = ArtworkOf::Portrait(row.artist_id.into());
    let record = library.artwork_record(of).unwrap().unwrap();
    assert_eq!(record.of.own_art, OwnArt::Usable);
    assert_eq!(library.artwork_wanted(ArtworkRole::Portrait).unwrap(), []);
    shown
}

/// An empty picture folder that is a root of the server.
fn picture_folder(rig: &Rig) -> crate::testing::Scratch {
    let folder = crate::testing::Scratch::new();
    let index = r#"{"format": 1, "artists": []}"#;
    std::fs::write(folder.path().join("index.json"), index).unwrap();
    let path = folder.path().to_str().unwrap();
    rig.server.add_root("artists", path).unwrap();
    folder
}

#[test]
fn portrait_of_a_redirected_row_is_the_survivors() {
    let mut rig = Rig::new();
    write(&mut rig, "Low Field", "Iris Vane", "Iris Vane", None);
    write(&mut rig, "Tin Weather", "Iris Vane", "Iris Vane", None);
    rig.scan();
    let folder = picture_folder(&rig);
    portrait(
        folder.path(),
        "by-name/Iris Vane",
        "me.jpg",
        &jpeg(20, 20, [40, 40, 200]),
    );
    import(&rig, folder.path(), 0xc1).unwrap();
    let by_name = folder_portrait(&rig);

    write(&mut rig, "Low Field", "Iris Vane", "Iris Vane", Some(IRIS));
    rig.scan();
    assert_eq!(rig.one("SELECT count(*) FROM entity_successor"), "1");
    assert_eq!(folder_portrait(&rig), by_name);
    // The folder is read again as files change, and drops it no more than before.
    let counts = import(&rig, folder.path(), 0xc2).unwrap();
    let found = (
        counts.artists,
        counts.by_name,
        counts.without,
        counts.dropped,
    );
    assert_eq!(found, (1, 1, 0, 0));
    assert_eq!(folder_portrait(&rig), by_name);

    // One of the artist's own goes first, for as long as there is one.
    portrait(folder.path(), IRIS, "me.jpg", &jpeg(20, 20, [200, 40, 40]));
    let counts = import(&rig, folder.path(), 0xc3).unwrap();
    assert_eq!((counts.artists, counts.by_mbid), (1, 1));
    assert_eq!((counts.by_name, counts.without), (0, 0));
    assert_ne!(folder_portrait(&rig), by_name);
    std::fs::remove_dir_all(folder.path().join(IRIS)).unwrap();
    import(&rig, folder.path(), 0xc4).unwrap();
    assert_eq!(folder_portrait(&rig), by_name);
}

#[test]
fn survivor_with_no_id_keeps_the_portrait_of_their_name() {
    let mut rig = Rig::new();
    write(&mut rig, "Low Field", "Iris Vane", "Iris Vane", None);
    write(
        &mut rig,
        "Tin Weather",
        "Moss Trio",
        "Moss Trio",
        Some(IRIS),
    );
    rig.scan();
    let folder = picture_folder(&rig);
    let blue = jpeg(20, 20, [40, 40, 200]);
    portrait(folder.path(), "by-name/Iris Vane", "me.jpg", &blue);
    merge(
        &rig,
        artist(&rig, "Moss Trio").0,
        artist(&rig, "Iris Vane").0,
    );
    let counts = import(&rig, folder.path(), 0xc1).unwrap();
    assert_eq!((counts.by_mbid, counts.by_name), (0, 1));
    let by_name = folder_portrait(&rig);

    // One found by the merged artist's ID is theirs, and shows where the survivor has
    // none.
    let red = jpeg(20, 20, [200, 40, 40]);
    portrait(folder.path(), IRIS, "me.jpg", &red);
    let counts = import(&rig, folder.path(), 0xc2).unwrap();
    assert_eq!((counts.by_mbid, counts.by_name), (0, 1));
    assert_eq!((counts.artists, counts.without), (1, 0));
    assert_eq!(folder_portrait(&rig), by_name);
    std::fs::remove_dir_all(folder.path().join("by-name")).unwrap();
    let counts = import(&rig, folder.path(), 0xc3).unwrap();
    assert_eq!((counts.by_mbid, counts.by_name), (1, 0));
    assert_eq!((counts.dropped, counts.without), (1, 0));
    assert_ne!(folder_portrait(&rig), by_name);
}

#[test]
fn unreadable_portrait_counts_only_for_an_artist_with_none() {
    let mut rig = Rig::new();
    write(&mut rig, "Low Field", "Iris Vane", "Iris Vane", None);
    write(&mut rig, "Tin Weather", "Moss Trio", "Moss Trio", None);
    rig.scan();
    let folder = picture_folder(&rig);
    let blue = jpeg(20, 20, [40, 40, 200]);
    portrait(folder.path(), "by-name/Iris Vane", "me.jpg", &blue);
    portrait(folder.path(), "by-name/Moss Trio", "me.jpg", b"no picture");
    merge(
        &rig,
        artist(&rig, "Moss Trio").0,
        artist(&rig, "Iris Vane").0,
    );
    let counts = import(&rig, folder.path(), 0xc1).unwrap();
    assert_eq!(
        (counts.by_name, counts.without, counts.unreadable),
        (1, 0, 0)
    );
    std::fs::remove_dir_all(folder.path().join("by-name/Iris Vane")).unwrap();
    let counts = import(&rig, folder.path(), 0xc2).unwrap();
    assert_eq!(
        (counts.by_name, counts.without, counts.unreadable),
        (0, 1, 1)
    );
}

/// Two names that the folder makes the same are no two artists once merged, but are
/// beside a third.
#[test]
fn names_of_one_artist_do_not_collide() {
    let mut rig = Rig::new();
    write(&mut rig, "Low Field", "Moss/Trio<", "Moss/Trio<", None);
    write(&mut rig, "Tin Weather", "Moss?Trio<", "Moss?Trio<", None);
    rig.scan();
    let folder = picture_folder(&rig);
    named_portrait(folder.path(), "by-name/Moss_Trio_", None);
    let counts = import(&rig, folder.path(), 0xc1).unwrap();
    assert_eq!((counts.by_name, counts.ambiguous), (0, 2));

    merge(
        &rig,
        artist(&rig, "Moss?Trio<").0,
        artist(&rig, "Moss/Trio<").0,
    );
    let counts = import(&rig, folder.path(), 0xc2).unwrap();
    assert_eq!((counts.artists, counts.by_name), (1, 1));
    assert_eq!((counts.without, counts.ambiguous), (0, 0));

    write(&mut rig, "Salt Road", "Moss/Trio>", "Moss/Trio>", None);
    rig.scan();
    let counts = import(&rig, folder.path(), 0xc3).unwrap();
    assert_eq!((counts.artists, counts.by_name), (2, 0));
    assert_eq!((counts.without, counts.ambiguous), (2, 2));
    // The manifest names one of the merged artist's names, and nobody else's, for
    // another picture. The survivor shows it, not the one that was held for them.
    let shown = || {
        let page = rig.library.list_artists(&ListParams::default()).unwrap();
        let mut rows = page.items.into_iter();
        let row = rows.find(|row| row.name.as_deref() == Some("Moss/Trio<"));
        row.filter(|row| row.portrait).unwrap().image_id.unwrap()
    };
    let earlier = shown();
    named_portrait(folder.path(), "by-name/Moss_Trio_", Some("Moss?Trio<"));
    let blue = jpeg(20, 20, [40, 40, 200]);
    std::fs::write(folder.path().join("by-name/Moss_Trio_/me.jpg"), blue).unwrap();
    let counts = import(&rig, folder.path(), 0xc4).unwrap();
    assert_eq!((counts.artists, counts.by_name), (2, 1));
    assert_eq!((counts.without, counts.ambiguous), (1, 1));

    assert_ne!(shown(), earlier);
    let held = "SELECT p.width FROM artist_image ap JOIN image p ON p.id = ap.image_id";
    assert_eq!(rig.rows(held), ["20", "20"]);
    // It names both artists, and then only the merged one, by the name of either row.
    let rename = |of: Id, name: &str| {
        let request = request("library.editMetadata");
        let edit = rig
            .library
            .set_metadata_edit(request, Kind::Artist, of, "name", name);
        assert!(edit.unwrap().projected);
    };
    let other = artist(&rig, "Moss/Trio>").1;
    rename(other, "Moss?Trio<");
    let counts = import(&rig, folder.path(), 0xc5).unwrap();
    assert_eq!((counts.by_name, counts.ambiguous), (0, 2));
    rename(other, "Moss:Trio>");
    rename(artist(&rig, "Moss/Trio<").1, "Moss?Trio<");
    let counts = import(&rig, folder.path(), 0xc6).unwrap();
    assert_eq!((counts.by_name, counts.ambiguous), (1, 1));
}

/// Catalog version 10 left a merged artist's albums on the merged row, and made two
/// artists where one is a redirect now.
#[test]
fn earlier_catalog_version_is_projected_again() {
    let mut rig = two_trios();
    write(&mut rig, "Salt Road", "Iris Vane", "Iris Vane", Some(IRIS));
    rig.scan();
    let ((stays, _), (goes, _)) = (artist(&rig, "The Moss Trio"), artist(&rig, "Moss Trio"));
    merge(&rig, goes, stays);
    let now = projected_catalog_dump(&rig.library);
    assert_eq!(wall(&rig).len(), 2);

    let split = format!("DELETE FROM entity_successor WHERE entity_id <> {goes};");
    for split in ["", split.as_str()] {
        crate::invent::testing::tamper(
            &rig.library,
            &format!(
                "UPDATE library_setting SET value_json = replace(value_json, '\"catalog\":{}',
                   '\"catalog\":10') WHERE key = 'identity.versions';
                 {split}
                 UPDATE artist SET listed = 1, filed_name = lower(display_name);
                 UPDATE artist_tile_shelf SET artist_id = {goes}
                   WHERE filed_title = 'tin weather';",
                ritornel_domain::CATALOG_VERSION
            ),
        );
        assert_ne!(projected_catalog_dump(&rig.library), now);
        assert!(rig.library.catch_up_catalog().unwrap().projected);
        assert_eq!(projected_catalog_dump(&rig.library), now, "{split:?}");
    }
}
