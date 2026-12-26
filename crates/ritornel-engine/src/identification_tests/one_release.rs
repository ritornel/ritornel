//! One release read alone: that it is identified by the very same as when the whole
//! library is read, also where what its files are turns on others.

use super::by_hand::{open, refuse};
use super::*;
use crate::LibraryStore;
use crate::invent::testing::tamper;

/// What each release says, by the read of all and by its own, which have to be the
/// same. Those that miss a file are among them.
pub(super) fn both_ways(library: &LibraryStore) -> BTreeMap<Id, Evidence> {
    let all = library.read(Releases::read).unwrap();
    let ids = library.read(|connection| {
        let sql = "SELECT public_uuid FROM release r WHERE NOT EXISTS (
                     SELECT 1 FROM entity_successor WHERE entity_id = r.id)";
        let mut ids = connection.prepare(sql)?;
        let ids = ids.query_map([], |row| Ok(Id::from_bytes(row.get("public_uuid")?)))?;
        Ok(ids.collect::<Result<Vec<_>, _>>()?)
    });
    let both = ids.unwrap().into_iter().map(|id| {
        let of_all = all.evidence_there(id).unwrap_or_default();
        let alone = library.evidence_about(id).unwrap().evidence;
        assert_eq!(alone, of_all);
        assert_eq!(alone.hashes().unwrap(), of_all.hashes().unwrap());
        (id, alone)
    });
    both.collect()
}

/// That of the release with an album of this name.
fn of(rig: &Rig, name: &str) -> Evidence {
    let mut all = both_ways(&rig.library).into_values();
    all.find(|of| of.album.names.iter().any(|of| of == name))
        .unwrap()
}

fn put_log(rig: &mut Rig, folder: &str, songs: &[Song], start: u32) {
    let text = log(songs, start);
    write(rig, &format!("{folder}/rip.log"), text.as_bytes());
}

/// Other albums around those of a test, with logs of their own.
fn others(rig: &mut Rig) {
    for (folder, songs, seed) in [
        ("Fern Depot/Copper Hours", SECOND, 70),
        ("Moss Arcade/Glass Relay", FIRST, 80),
    ] {
        let album = folder.split_once('/').unwrap().1;
        files(rig, folder, &songs, seed, &[("TALB", album)]);
        put_log(rig, folder, &songs, 0);
    }
}

#[test]
fn invented_library_is_the_same() {
    let library = crate::invent::testing::library(30).store;
    assert!(both_ways(&library).len() >= 30);
}

#[test]
fn album_with_its_log_is_the_same() {
    let mut rig = ripped();
    others(&mut rig);
    rig.scan();
    assert_eq!(both_ways(&rig.library).len(), 3);
    assert_eq!(of(&rig, "Tin Weather").discs, [disc(&FIRST, 0)]);
}

#[test]
fn set_of_discs_is_the_same() {
    let mut rig = set();
    others(&mut rig);
    rig.scan();
    assert_eq!(
        of(&rig, "Tin Weather").discs,
        [disc(&FIRST, 0), disc(&SECOND, 3)]
    );
}

/// The file before the first track, numbered 0 or as the first, with and without a
/// log that tells.
#[test]
fn hidden_track_is_the_same() {
    for number in ["0", "1"] {
        for has_log in [true, false] {
            let mut rig = Rig::new();
            let album = [("TALB", "Tin Weather"), ("TPE2", "Moss Arcade")];
            files(&mut rig, FOLDER, &FIRST, 10, &album);
            let own = [("TIT2", "Tin Overture"), ("TPE1", "Moss Arcade")];
            let tags = [&own[..], &album, &[("TRCK", number)]].concat();
            let path = format!("{FOLDER}/00 - Tin Overture.aiff");
            write(&mut rig, &path, &aiff(320, 40, &tags));
            if has_log {
                put_log(&mut rig, FOLDER, &FIRST, 320);
            }
            others(&mut rig);
            rig.scan();
            let hidden = of(&rig, "Tin Weather")
                .album
                .files
                .iter()
                .any(|of| of.hidden);
            assert_eq!(hidden, has_log || number == "0", "{number} {has_log}");
        }
    }
}

#[test]
fn disc_without_its_gaps_is_the_same() {
    let logged = [("Paper Tides", 1_075), ("Low Sun", 1_210), ("Relay", 900)];
    let gapless = [("Paper Tides", 1_000), ("Low Sun", 1_100), ("Relay", 900)];
    let mut rig = Rig::new();
    files(&mut rig, FOLDER, &gapless, 10, &[("TALB", "Tin Weather")]);
    put_log(&mut rig, FOLDER, &logged, 0);
    rig.scan();
    assert!(of(&rig, "Tin Weather").discs[0].gapless);
}

/// The logs in a folder without music count for the one around it, and those above
/// for a folder that they cover.
#[test]
fn log_in_another_folder_is_the_same() {
    for (place, has_music, expected) in [
        ("Moss Arcade/Tin Weather/Logs", false, 1),
        ("Moss Arcade/Tin Weather/Logs", true, 0),
        ("Moss Arcade", false, 1),
        ("Moss Arcade", true, 0),
        ("Fern Depot", false, 0),
    ] {
        let mut rig = Rig::new();
        files(&mut rig, FOLDER, &FIRST, 10, &[("TALB", "Tin Weather")]);
        put_log(&mut rig, place, &FIRST, 0);
        if has_music {
            let loose = [("TIT2", "Ember"), ("TALB", "Loose Ends")];
            write(
                &mut rig,
                &format!("{place}/Ember.aiff"),
                &aiff(33, 90, &loose),
            );
        }
        rig.scan();
        let discs = of(&rig, "Tin Weather").discs.len();
        assert_eq!(discs, expected, "{place} {has_music}");
    }
}

/// The folder above is the library's own, in which every other album is too.
#[test]
fn log_in_the_root_is_the_same() {
    for (path, expected) in [("rip.log", 1), ("Fern Depot/rip.log", 0)] {
        let mut rig = Rig::new();
        files(
            &mut rig,
            "Tin Weather",
            &FIRST,
            10,
            &[("TALB", "Tin Weather")],
        );
        write(&mut rig, path, log(&FIRST, 0).as_bytes());
        rig.scan();
        assert_eq!(of(&rig, "Tin Weather").discs.len(), expected, "{path}");
    }
}

/// Two folders are the discs of one album by their names. Files right in the
/// library's own folder are beside them.
#[test]
fn disc_that_a_folder_names_is_the_same() {
    for above in ["", "Moss Arcade/Tin Weather/"] {
        for (second, is_told) in [("CD2", true), ("Bonus", false)] {
            let mut rig = Rig::new();
            let tags = [("TALB", "Tin Weather")];
            files(&mut rig, &format!("{above}CD1"), &FIRST, 10, &tags);
            files(&mut rig, &format!("{above}{second}"), &SECOND, 20, &tags);
            let loose = [("TIT2", "Ember"), ("TALB", "Loose Ends")];
            write(&mut rig, "Ember.aiff", &aiff(33, 90, &loose));
            rig.scan();
            let discs = both_ways(&rig.library)
                .into_values()
                .flat_map(|of| of.album.files);
            let told = discs.filter(|of| of.disc.is_some()).count();
            assert_eq!(told, if is_told { 6 } else { 0 }, "{above} {second}");
        }
    }
}

/// A title says which disc it is, unless a file anywhere has it on another.
#[test]
fn disc_that_a_title_names_is_the_same() {
    const TITLE: &str = "Tin \"Weather\" é (Disc 2)";
    for (tagged, expected) in [("1", Some(2)), ("3", None)] {
        let mut rig = Rig::new();
        files(&mut rig, FOLDER, &FIRST, 10, &[("TALB", TITLE)]);
        let other = [("TALB", TITLE), ("TPOS", tagged), ("TPE2", "Fern Depot")];
        files(&mut rig, "Elsewhere/Far", &SECOND[..1], 20, &other);
        rig.scan();
        let all = both_ways(&rig.library).into_values();
        let mut files = all.flat_map(|of| of.album.files);
        let first = files.find(|of| of.title == "Low Sun").unwrap();
        assert_eq!(first.disc, expected, "{tagged}");
        // Also where the tags are to be read again.
        tamper(
            &rig.library,
            "UPDATE source_item_facts SET extractor_version = 0",
        );
        both_ways(&rig.library);
    }
}

/// What a listener corrected counts, and may be what contradicts a title.
#[test]
fn corrected_tags_are_the_same() {
    const TITLE: &str = "Tin Weather (Disc 2)";
    let mut rig = Rig::new();
    files(&mut rig, FOLDER, &FIRST, 10, &[("TALB", TITLE)]);
    files(
        &mut rig,
        "Elsewhere/Far",
        &SECOND[..1],
        20,
        &[("TALB", "Far")],
    );
    rig.scan();
    let disc = |rig: &Rig| {
        let all = both_ways(&rig.library).into_values();
        let mut files = all.flat_map(|of| of.album.files);
        files.find(|of| of.title == "Low Sun").unwrap().disc
    };
    assert_eq!(disc(&rig), Some(2));
    let far = rig.one("SELECT id FROM source_item WHERE provider_key LIKE 'Elsewhere/%'");
    let value = |field: &str, value: &str| {
        serde_json::json!({
            "item": far.parse::<i64>().unwrap(), "field": field, "ordinal": 0,
            "value": value, "origin": "library",
        })
    };
    let record = serde_json::json!({
        "values": [value("album", TITLE), value("disc_number", "4")],
    });
    let sql = format!(
        "INSERT INTO curation_decision
           (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
         VALUES (randomblob(16), 'confirm', 'actor', 'person', '{record}', 1, 1)"
    );
    tamper(&rig.library, &sql);
    assert_eq!(disc(&rig), None);
}

#[test]
fn copies_and_files_that_are_missing_are_the_same() {
    let mut rig = Rig::new();
    let tags = [("TALB", "Tin Weather")];
    files(&mut rig, FOLDER, &FIRST, 10, &tags);
    put_log(&mut rig, FOLDER, &FIRST, 0);
    files(&mut rig, "Copies/Tin Weather", &FIRST, 10, &tags);
    rig.scan();
    both_ways(&rig.library);
    for path in [FOLDER, "Copies/Tin Weather"] {
        std::fs::remove_file(rig.root().join(path).join("02 Low Sun.aiff")).unwrap();
        rig.scan();
        both_ways(&rig.library);
    }
    assert!(evidence(&rig).is_empty());
    assert_eq!(of(&rig, "Tin Weather").album.files.len(), 2);
}

#[tokio::test]
async fn named_and_refused_release_is_the_same() {
    let mut rig = ripped();
    others(&mut rig);
    let id = "MusicBrainz Album Id\x0000000000-0000-4000-8000-0000000000c9";
    let tags = [("TALB", "Tin Weather"), ("TXXX", id)];
    files(&mut rig, FOLDER, &FIRST, 10, &tags);
    rig.scan();
    let release = open(&rig)["Tin Weather"];
    let decision = decided(&of(&rig, "Tin Weather"), &one()).await;
    let read = rig.library.identifiable().unwrap().unwrap();
    let decisions = BTreeMap::from([(release, decision)]).into();
    assert!(rig.library.store_decisions(read.mark, decisions).unwrap());
    refuse(&rig.library, 1, release, "1").unwrap();
    let of = of(&rig, "Tin Weather");
    assert!(of.identifiers.iter().all(|of| of.len() == 1));
    assert!(!of.refused.is_empty());
}

/// A release of which no file is there has none to correct, so no correction is
/// read for it.
#[test]
fn release_without_files_reads_no_corrections() {
    let mut rig = Rig::new();
    files(&mut rig, FOLDER, &FIRST, 10, &[("TALB", "Tin Weather")]);
    rig.scan();
    let (&id, _) = both_ways(&rig.library).iter().next().unwrap();
    let unreadable = "INSERT INTO curation_decision
           (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
         VALUES (randomblob(16), 'confirm', 'actor', 'person', '{\"values\": 1}', 1, 1)";
    tamper(&rig.library, unreadable);
    rig.library.evidence_about(id).unwrap_err();
    tamper(
        &rig.library,
        "UPDATE source_item SET missing_since_ms = 1 WHERE item_kind = 'file'",
    );
    let about = rig.library.evidence_about(id).unwrap();
    assert_eq!(about.evidence, Evidence::default());
}

/// Two releases that were joined are one, by the row of either.
#[test]
fn joined_release_is_the_same() {
    let mut rig = Rig::new();
    files(&mut rig, "a", &FIRST, 10, &[("TALB", "Tin Weather")]);
    files(&mut rig, "b", &SECOND, 20, &[("TALB", "Copper Hours")]);
    rig.scan();
    tamper(
        &rig.library,
        "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
         SELECT max(id), 'release', min(id), 1 FROM release",
    );
    let all = both_ways(&rig.library);
    let files: Vec<_> = all.values().map(|of| of.album.files.len()).collect();
    assert_eq!(files, [6]);
}
