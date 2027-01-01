//! A library's first scan shows albums while it still reads: what it shows on
//! the way, that the library ends as if they had been shown once, and that no
//! later scan does so. See "Scanning and audio hashing" in
//! docs/internals/identity.md.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ritornel_domain::library::Kind;

use crate::artwork_choice_tests::{hide_cover, hide_portrait};
use crate::history_tests::search_invalidation_tests::listen_record;
use crate::proposal_tests::id3;
use crate::scan_tests::{Rig, scrobble};
use crate::{
    CATALOG_PROJECT_METHOD, Clock, Id, JobState, OsEntropy, ScanRun, ScanSettings, WriteRequest,
};

/// Shown once, at the end.
pub(crate) const AT_ONCE: ScanSettings = ScanSettings {
    show_files: usize::MAX,
    ..settings(10_000)
};

pub(crate) const fn settings(batch_files: usize) -> ScanSettings {
    ScanSettings {
        batch_files,
        threads: 2,
        show_files: 1,
        show_rest: 0,
        staged_bytes: 64 << 20,
        fail_after_step: None,
    }
}

/// A short WAV of the audio `seed` makes, tagged after it.
pub(crate) fn wav(seed: u16, tags: &[(&str, &str)]) -> Vec<u8> {
    wav_of(400, seed, tags)
}

fn wav_of(samples: u16, seed: u16, tags: &[(&str, &str)]) -> Vec<u8> {
    let samples: Vec<u8> = (0..samples)
        .flat_map(|at| (at.wrapping_mul(7) ^ seed).to_le_bytes())
        .collect();
    let size = |len: usize| u32::try_from(len).unwrap().to_le_bytes();
    let mut body = b"WAVEfmt \x10\0\0\0\x01\0\x01\0".to_vec();
    body.extend(8000_u32.to_le_bytes());
    body.extend(16000_u32.to_le_bytes());
    body.extend(b"\x02\0\x10\0data");
    body.extend(size(samples.len()));
    body.extend(samples);
    let tag = id3(tags);
    body.extend(b"id3 ");
    body.extend(size(tag.len()));
    body.extend(tag);
    [b"RIFF".as_slice(), &size(body.len()), &body].concat()
}

/// Invented numbers, the same for the same seed.
pub(crate) struct Dice(pub(crate) u64);

impl Dice {
    pub(crate) fn below(&mut self, sides: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % sides
    }
}

pub(crate) type Tree = BTreeMap<String, Vec<u8>>;

/// Albums of every layout, in a tree the dice choose: by artists whose ID only
/// some files give, in one folder, on discs in folders of their own, of various
/// artists, as a second edition or a copy elsewhere, with a file that is not
/// audio or another album in a folder inside, and files on none.
pub(crate) fn tree(dice: &mut Dice) -> Tree {
    let mut tree = Tree::new();
    let mut audio = 0_u16;
    let mut songs: Vec<(String, String, u16)> = Vec::new();
    for album in 0..4 + dice.below(8) {
        let artist = format!("Artist {}", dice.below(4));
        let title = format!("Album {album}");
        let folder = format!("{artist}/{title}");
        let layout = dice.below(6);
        // Some files give an artist's ID, where others only name them.
        let has_id = layout != 1 && dice.below(3) == 0;
        let id = artist.replace("Artist ", "3f1c2d4e-5a6b-4c7d-8e9f-00000000000");
        let id = format!("MusicBrainz Artist Id\0{id}");
        let mut own = Vec::new();
        for track in 1..=1 + dice.below(5) {
            audio += 1;
            let song = format!("Song {album} {track}");
            let number = track.to_string();
            let by = match layout {
                1 => format!("Guest {track}"),
                _ => artist.clone(),
            };
            let mut tags = vec![
                ("TIT2", song.as_str()),
                ("TPE1", by.as_str()),
                ("TALB", title.as_str()),
                ("TRCK", number.as_str()),
            ];
            if layout == 2 {
                tags.push(("TPE2", artist.as_str()));
            }
            if has_id {
                tags.push(("TXXX", id.as_str()));
            }
            let place = match layout {
                3 => format!("{folder}/CD{}/{track}.wav", 1 + track % 2),
                4 => format!("{artist}/{title} (Disc {})/{track}.wav", 1 + track % 2),
                _ => format!("{folder}/{track}.wav"),
            };
            tree.insert(place, wav(audio, &tags));
            own.push((song.clone(), by.clone(), audio));
        }
        if dice.below(4) == 0 {
            tree.insert(format!("{folder}/scratched.flac"), b"not audio".to_vec());
        }
        // An album in a folder that sorts among the files of this one.
        if dice.below(4) == 0 {
            audio += 1;
            let inner = format!("{title} at home");
            let tags = [("TIT2", "Demo"), ("TPE1", &*artist), ("TALB", &*inner)];
            tree.insert(format!("{folder}/1 home/1.wav"), wav(audio, &tags));
            tree.insert(format!("{folder}/2 home/1.wav"), wav(audio, &tags));
        }
        // Another edition, under its own title, or a copy under the same.
        if dice.below(3) == 0 {
            let edition = match dice.below(2) {
                0 => title.clone(),
                _ => format!("{title} (Deluxe)"),
            };
            let root = ["AA Editions", "ZZ Editions"][dice.below(2) as usize];
            for (at, (song, by, audio)) in own.iter().enumerate() {
                let number = (at + 1).to_string();
                let tags = [
                    ("TIT2", song.as_str()),
                    ("TPE1", by.as_str()),
                    ("TALB", edition.as_str()),
                    ("TRCK", number.as_str()),
                ];
                tree.insert(format!("{root}/{edition}/{number}.wav"), wav(*audio, &tags));
            }
        }
        songs.extend(own);
    }
    // A compilation of songs that are on the other albums too.
    for track in 1..=dice.below(6) {
        let (song, by, audio) = &songs[dice.below(songs.len() as u64) as usize];
        let number = track.to_string();
        let tags = [
            ("TIT2", song.as_str()),
            ("TPE1", by.as_str()),
            ("TPE2", "Various Artists"),
            ("TALB", "Compiled"),
            ("TRCK", number.as_str()),
        ];
        tree.insert(format!("Compiled/{track}.wav"), wav(*audio, &tags));
    }
    for loose in 0..dice.below(4) {
        audio += 1;
        let song = format!("Loose {loose}");
        let tags = [("TIT2", song.as_str()), ("TPE1", "Artist 1")];
        tree.insert(format!("{loose} loose.wav"), wav(audio, &tags));
    }
    tree
}

pub(crate) fn rig_of(tree: &Tree) -> Rig {
    let mut rig = Rig::with_entropy(Arc::new(OsEntropy));
    write(&mut rig, tree);
    rig
}

fn write(rig: &mut Rig, tree: &Tree) {
    write_in(&rig.root(), tree);
}

fn write_in(root: &Path, tree: &Tree) {
    for (path, bytes) in tree {
        let to = root.join(path);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::write(&to, bytes).unwrap();
    }
}

/// Scans the main root, each step a second after the one before.
pub(crate) fn scan(rig: &mut Rig, settings: ScanSettings) {
    let (run, row) = rig.start(settings);
    carry_on(rig, run, row, |_| {});
}

/// Carries a scan on to its end, and calls `after` after each of its steps.
fn carry_on(rig: &mut Rig, mut run: ScanRun, row: i64, mut after: impl FnMut(&Rig)) {
    let stop = AtomicBool::new(false);
    loop {
        rig.clock.set(rig.clock.now_ms() + 1000);
        run.prepare(&stop, &mut |_| {}).unwrap();
        let done = run.commit(&rig.library).unwrap();
        run.save_progress(&rig.server).unwrap();
        after(rig);
        if done.is_some() {
            break;
        }
    }
    let ended = rig.server.finish_job(row, JobState::Succeeded, None);
    ended.unwrap();
}

/// How often what was read was shown before the scan's end.
fn shown_early(rig: &Rig) -> usize {
    let sql =
        format!("SELECT count(*) FROM library_revision WHERE method = '{CATALOG_PROJECT_METHOD}'");
    rig.one(&sql).parse().unwrap()
}

/// The catalog without its own IDs and times: every column of every row, by the
/// first of the files that are on it. An ID of another row is what that row is:
/// the first file on it, who a credit names, or what a picture holds.
pub(crate) fn catalog(rig: &Rig) -> Vec<String> {
    let first_file = |of: &str, id: &str| {
        format!(
            "(SELECT min(o.provider_key) FROM placement s
              JOIN source_item o ON o.id = s.source_item_id WHERE s.{of}_id = {id})"
        )
    };
    let named = |of: &str, id: &str| match of {
        "recording" | "track" | "release" | "release_group" => first_file(of, id),
        "source_item" => format!("(SELECT provider_key FROM source_item WHERE id = {id})"),
        "artist" => format!("(SELECT display_name FROM artist WHERE id = {id})"),
        "image" => format!("(SELECT hex(content_hash) FROM image WHERE id = {id})"),
        "artist_credit" => format!(
            "(SELECT group_concat(who, '') FROM (
                SELECT n.position || a.display_name || a.display_sort_name || n.credited_name
                       || n.join_phrase AS who
                FROM artist_credit_name n
                LEFT JOIN entity_successor s ON s.entity_id = n.artist_id
                JOIN artist a ON a.id = coalesce(s.successor_id, n.artist_id)
                WHERE n.artist_credit_id = {id} ORDER BY n.position))"
        ),
        other => panic!("a reference to {other}"),
    };
    let mut all = Vec::new();
    for table in [
        "placement",
        "recording",
        "release_group",
        "release",
        "track",
    ] {
        let columns = rig.rows(&format!(
            "SELECT c.name, coalesce(f.\"table\", '') FROM pragma_table_info('{table}') c
             LEFT JOIN pragma_foreign_key_list('{table}') f ON f.\"from\" = c.name AND f.seq = 0
             WHERE c.name NOT IN ('id', 'rev', 'public_uuid', 'tile_key')
               AND c.name NOT LIKE '%\\_at\\_ms' ESCAPE '\\'
             GROUP BY c.name ORDER BY c.cid"
        ));
        let columns = columns.iter().map(|column| {
            let (name, of) = column.split_once('|').unwrap();
            match of {
                "" => name.to_owned(),
                "entity" => named(name.strip_suffix("_id").unwrap(), name),
                _ => named(of, name),
            }
        });
        let columns: Vec<String> = columns.collect();
        let (whose, live) = match table {
            "placement" => (named("source_item", "source_item_id"), "1".to_owned()),
            _ => {
                let live = format!("id IN (SELECT {table}_id FROM placement)");
                (first_file(table, &format!("{table}.id")), live)
            }
        };
        let mut rows = rig.rows(&format!(
            "SELECT '{table}', {whose}, {} FROM {table} WHERE {live}",
            columns.join(", ")
        ));
        rows.sort();
        all.extend(rows);
    }
    all.extend(rig.rows(
        "SELECT 'artist', a.display_name, a.display_sort_name, a.match_name FROM artist a
         WHERE a.id NOT IN (SELECT entity_id FROM entity_successor) ORDER BY 2, 3, 4",
    ));
    all
}

/// The files in the order they were added.
fn order_added(rig: &Rig) -> Vec<String> {
    rig.rows("SELECT provider_key FROM source_item ORDER BY first_seen_at_ms, id")
}

/// The entities that a later file joined to another, all of which lead to it.
fn emptied(rig: &Rig) -> usize {
    let gone = "FROM entity e WHERE e.kind <> 'artist' AND e.id NOT IN (
        SELECT recording_id FROM placement
        UNION SELECT track_id FROM placement WHERE track_id IS NOT NULL
        UNION SELECT release_id FROM placement WHERE release_id IS NOT NULL
        UNION SELECT release_group_id FROM placement WHERE release_group_id IS NOT NULL)";
    let stranded = rig.one(&format!(
        "SELECT count(*) {gone} AND e.id NOT IN (SELECT entity_id FROM entity_successor)"
    ));
    assert_eq!(stranded, "0", "every entity that was shown leads somewhere");
    rig.one(&format!("SELECT count(*) {gone}")).parse().unwrap()
}

/// The rows that only one of two libraries has.
fn differing(one: &[String], other: &[String]) -> Vec<String> {
    let only = |a: &[String], b: &[String], of: &str| -> Vec<String> {
        let rows = a.iter().filter(|row| !b.contains(row));
        rows.map(|row| format!("{of}: {row}")).collect()
    };
    [only(one, other, "early"), only(other, one, "once")].concat()
}

#[test]
fn library_ends_as_if_shown_once() {
    let (mut early, mut wrong) = (0, Vec::new());
    for seed in 1..=24_u64 {
        let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let tree = tree(&mut dice);
        let batch_files = 1 + dice.below(12) as usize;
        let mut whole = rig_of(&tree);
        scan(
            &mut whole,
            ScanSettings {
                show_files: usize::MAX,
                ..settings(batch_files)
            },
        );
        assert_eq!(shown_early(&whole), 0);
        let mut parts = rig_of(&tree);
        scan(&mut parts, settings(batch_files));
        assert!(parts.library.plan().unwrap().is_none(), "seed {seed}");
        early += shown_early(&parts);
        emptied(&parts);
        assert_eq!(order_added(&parts), order_added(&whole), "seed {seed}");
        let (one, other) = (catalog(&parts), catalog(&whole));
        if one != other {
            wrong.push((seed, batch_files, differing(&one, &other)));
        }
    }
    assert!(wrong.is_empty(), "{} trees differ: {wrong:#?}", wrong.len());
    assert!(early > 24, "albums were shown early: {early}");
}

/// An album of these songs, each with its number, sound and title.
pub(crate) fn album(tree: &mut Tree, folder: &str, title: &str, id: &str, songs: &[u16]) {
    let id = format!("MusicBrainz Album Id\0{id}");
    for (at, &sound) in songs.iter().enumerate() {
        let (song, number) = (format!("Song {sound}"), (at + 1).to_string());
        let tags = [
            ("TIT2", song.as_str()),
            ("TPE1", "Moss Arcade"),
            ("TPE2", "Moss Arcade"),
            ("TALB", title),
            ("TRCK", number.as_str()),
            ("TXXX", id.as_str()),
        ];
        tree.insert(format!("{folder}/{sound}.wav"), wav(sound, &tags));
    }
}

/// Gives the album that this file is on another original date.
pub(crate) fn correct(rig: &Rig, file: &str) {
    let id = rig.library.read(|connection| {
        let sql = "SELECT e.public_uuid FROM placement p JOIN entity e ON e.id = p.release_group_id
                   JOIN source_item si ON si.id = p.source_item_id WHERE si.provider_key = ?1";
        Ok(connection.query_row(sql, [file], |row| row.get::<_, [u8; 16]>(0))?)
    });
    let request = WriteRequest {
        method: "library.editMetadata",
        command: None,
        client: None,
    };
    let id = Id::from_bytes(id.unwrap());
    let edit =
        rig.library
            .set_metadata_edit(request, Kind::ReleaseGroup, id, "original_date", "1971");
    assert!(edit.unwrap().projected);
}

/// A correction is kept by the ID of an album.
#[test]
fn choice_by_id_ends_showing_early() {
    let mut rig = rig_of(&five_albums());
    let (run, row) = rig.start(settings(4));
    let mut is_corrected = false;
    carry_on(&mut rig, run, row, |rig| {
        if !is_corrected && shown_early(rig) == 1 {
            correct(rig, "Moss Arcade/Album 1/CD1/2.wav");
            is_corrected = true;
        }
    });
    assert_eq!(shown_early(&rig), 2, "the first album and its correction");
    assert_eq!(albums(&rig).len(), 5);
}

/// A picture is kept by an artist's MusicBrainz ID, or else by the library's own.
#[test]
fn picture_of_an_artist_without_an_id_alone_ends_showing_early() {
    let id = "9f1c2d4e-5a6b-4c7d-8e9f-000000000005";
    for (artist, shown) in [(None, 1), (Some(id), 4)] {
        let mut rig = rig_of(&five_albums_by(artist));
        let (run, row) = rig.start(settings(4));
        let mut is_chosen = false;
        carry_on(&mut rig, run, row, |rig| {
            if !is_chosen && shown_early(rig) == 1 {
                hide_portrait(rig);
                is_chosen = true;
            }
        });
        assert!(is_chosen);
        assert_eq!(shown_early(&rig), shown, "{artist:?}");
    }
}

/// A star is kept by the ID of a song, and a cover by its files.
#[test]
fn star_and_chosen_cover_end_nothing() {
    let mut rig = rig_of(&five_albums());
    let (run, row) = rig.start(settings(4));
    let mut is_done = false;
    carry_on(&mut rig, run, row, |rig| {
        if !is_done && shown_early(rig) == 1 {
            let of = |column: &str| {
                let sql = format!(
                    "SELECT e.public_uuid FROM placement p
                     JOIN entity e ON e.id = p.{column} LIMIT 1"
                );
                let id = rig.library.read(|connection| {
                    Ok(connection.query_row(&sql, [], |row| row.get::<_, [u8; 16]>(0))?)
                });
                Id::from_bytes(id.unwrap())
            };
            let rate = WriteRequest {
                method: "library.rate",
                command: None,
                client: None,
            };
            let history = rig.library.history();
            let rated =
                history.set_rating(rate, of("recording_id"), Some(80), |_, _| String::new());
            rated.unwrap();
            assert!(hide_cover(rig, of("release_id")));
            is_done = true;
        }
    });
    assert!(is_done);
    assert_eq!(shown_early(&rig), 4, "every album but the last");
}

/// The album that a file is on, and that of the one play there is.
fn album_and_played(rig: &Rig, file: &str) -> (String, String) {
    let on = format!(
        "SELECT hex(e.public_uuid) FROM placement p JOIN entity e ON e.id = p.release_group_id
         JOIN source_item si ON si.id = p.source_item_id WHERE si.provider_key = '{file}'"
    );
    let played = "SELECT hex(e.public_uuid) FROM play_event p
                  JOIN heard_album h ON h.id = p.heard_album_id
                  JOIN entity e ON e.id = h.release_group_id";
    (rig.one(&on), rig.one(played))
}

/// Half of an album shares songs with the first one, by its name and artist, and
/// is shown as one with it. The rest parts them, and the first gets another ID.
#[test]
fn play_heard_meanwhile_ends_nothing_and_stays_on_its_album() {
    let id = |n: u16| format!("{n}f1c2d4e-5a6b-4c7d-8e9f-000000000001");
    let (mut tree, hits) = (Tree::new(), "Greatest Hits");
    album(
        &mut tree,
        "A",
        hits,
        &id(9),
        &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
    );
    album(&mut tree, "B", "Filler", &id(2), &[21, 22, 23, 24, 25]);
    album(&mut tree, "C", hits, &id(1), &[1, 2, 3, 31, 32]);
    album(&mut tree, "D", hits, &id(1), &[33, 34, 35, 36, 37]);
    for n in 0..12 {
        let songs: Vec<u16> = (0..5).map(|song| 41 + 5 * n + song).collect();
        let folder = format!("E{n:02}");
        album(&mut tree, &folder, &folder, &id(3), &songs);
    }
    let mut rig = rig_of(&tree);
    let (run, row) = rig.start(settings(5));
    let mut on = Vec::new();
    carry_on(&mut rig, run, row, |rig| {
        if on.is_empty() && shown_early(rig) == 1 {
            let track = "SELECT e.public_uuid FROM placement p JOIN entity e ON e.id = p.track_id
                         JOIN source_item si ON si.id = p.source_item_id
                         WHERE si.provider_key = 'A/5.wav'";
            let track = rig.library.read(|connection| {
                Ok(connection.query_row(track, [], |row| row.get::<_, [u8; 16]>(0))?)
            });
            let (history, now) = (rig.library.history(), rig.clock.now_ms());
            let listener = history.default_listener().unwrap().unwrap();
            let track = Id::from_bytes(track.unwrap());
            let started = now - 200_000;
            let (listen, stamps) =
                listen_record(&rig.library, 1, listener, track, started, 150_000, None);
            history.ingest_listen(&listen, stamps, None).unwrap();
        }
        if shown_early(rig) > 0 {
            let (album, played) = album_and_played(rig, "A/5.wav");
            assert_eq!(played, album, "after {} early", shown_early(rig));
            on.push((shown_early(rig), album));
        }
    });
    on.dedup();
    let last_early = shown_early(&rig);
    assert!(last_early > 2, "listening did not end it");
    let moved = on
        .windows(2)
        .any(|two| two[0].1 != two[1].1 && two[1].0 <= last_early);
    assert!(moved, "the album's ID moved on the way: {on:?}");
    let plays = "SELECT si.provider_key, t.plays FROM placement p
                 JOIN track t ON t.id = p.track_id
                 JOIN source_item si ON si.id = p.source_item_id WHERE t.plays > 0";
    assert_eq!(rig.rows(plays), ["A/5.wav|1"]);
}

#[test]
fn stop_after_a_batch_shows_nothing() {
    let mut rig = rig_of(&five_albums());
    let (run, row) = rig.start(settings(4));
    let stopped = Arc::new(AtomicBool::new(false));
    let cancel = rig.server.job_cancel(row, Arc::clone(&stopped)).unwrap();
    let mut run = run.with_cancel(cancel);
    rig.library.on_commit(Arc::new(move |committed| {
        if committed.method == "scan.step" {
            stopped.store(true, Ordering::SeqCst);
        }
    }));
    for _ in 0..2 {
        run.prepare(&AtomicBool::new(false), &mut |_| {}).unwrap();
        run.commit(&rig.library).unwrap();
    }
    assert_eq!(rig.one("SELECT count(*) FROM source_item"), "4");
    assert_eq!(shown_early(&rig), 0);
}

#[test]
fn showing_that_failed_is_tried_again() {
    let mut rig = rig_of(&five_albums());
    rig.library.fail_next_catalog_projections(1);
    scan(&mut rig, settings(4));
    assert_eq!(shown_early(&rig), 3, "the second album to the fourth");
    assert_eq!(albums(&rig).len(), 5);
}

/// Carries a scan on. Each batch is so many milliseconds in the reading, and as long again
/// passes before the next.
fn scan_taking(rig: &mut Rig, settings: ScanSettings, mut ms: impl FnMut() -> i64) {
    let (mut run, row) = rig.start(settings);
    let stop = AtomicBool::new(false);
    let mut is_done = false;
    while !is_done {
        run.prepare(&stop, &mut |_| {}).unwrap();
        rig.clock.set(rig.clock.now_ms() + ms());
        is_done = run.commit(&rig.library).unwrap().is_some();
        rig.clock.set(rig.clock.now_ms() + ms());
        run.save_progress(&rig.server).unwrap();
    }
    let ended = rig.server.finish_job(row, JobState::Succeeded, None);
    ended.unwrap();
}

/// A batch is made to end where the rest is to be over. Reading it takes longer than was
/// foreseen, or less, and what is recorded is what was read.
#[test]
fn batch_that_took_another_time_than_foreseen_is_recorded_whole() {
    let mut tree = Tree::new();
    for at in 1..=12_u16 {
        let songs: Vec<u16> = (1..=10).map(|song| at * 20 + song).collect();
        let id = format!("9f1c2d4e-5a6b-4c7d-8e9f-0000000000{at:02}");
        album(
            &mut tree,
            &format!("{at:02}"),
            &format!("Album {at}"),
            &id,
            &songs,
        );
    }
    let settings = ScanSettings {
        show_files: 50,
        show_rest: 30,
        ..settings(500)
    };
    for seed in 1..=20 {
        let mut rig = rig_of(&tree);
        let mut dice = Dice(seed);
        scan_taking(&mut rig, settings, || dice.below(2500) as i64);
        assert_eq!((albums(&rig).len(), tracks(&rig).len()), (12, 120));
        assert!(shown_early(&rig) > 0);
    }
}

/// A showing takes no time here, and counts as 33 ms: thirty times that is 990.
#[test]
fn showings_are_about_a_second_apart() {
    for (half_step, shown, fails) in [(500, 4, 0), (100, 1, 0), (500, 3, 1), (100, 0, 1)] {
        let mut rig = rig_of(&five_albums());
        rig.library.fail_next_catalog_projections(fails);
        let settings = ScanSettings {
            show_rest: 30,
            ..settings(4)
        };
        scan_taking(&mut rig, settings, || half_step);
        assert_eq!(shown_early(&rig), shown, "{half_step}, {fails} failed");
    }
}

/// How many of the imported plays are matched.
const BOUND: &str = "SELECT count(current_recording_id) FROM source_item
                     WHERE item_kind = 'scrobble_subject'";

/// A small folder and a large one are added after plays were imported. The scan
/// of the large one is cancelled, and what it had not read goes.
#[test]
fn library_with_imported_plays_matches_them_as_it_shows_albums() {
    let mut small = Tree::new();
    let id = "9f1c2d4e-5a6b-4c7d-8e9f-000000000001";
    album(&mut small, "A", "Single", id, &[71]);
    let mut rig = rig_of(&small);
    scrobble(&rig, "Moss Arcade", "Song 1 1");
    let large = rig.add_root("large");
    let root = rig.scratch.path().join("large");
    write_in(&root, &five_albums());
    let (run, row) = rig.start(settings(4));
    let queued = rig.queue(&large);
    carry_on(&mut rig, run, row, |_| {});
    let mut run = rig.claim(settings(4));
    for _ in 0..3 {
        run.prepare(&AtomicBool::new(false), &mut |_| {}).unwrap();
        run.commit(&rig.library).unwrap();
        run.save_progress(&rig.server).unwrap();
    }
    let ended = rig.server.finish_job(queued, JobState::Canceled, None);
    ended.unwrap();
    for album in 3..=5 {
        std::fs::remove_dir_all(root.join(format!("Moss Arcade/Album {album}"))).unwrap();
    }
    rig.try_scan(&large, settings(4)).unwrap();
    assert!(shown_early(&rig) > 0);
    assert_eq!(rig.one(BOUND), "1");
}

/// A first scan binds a play to the one song of its name that it has read. Then it reads
/// another of that name and another length, and is cancelled before it takes that back.
/// The next scan is not the first, and finds nothing.
#[test]
fn scan_after_a_cancelled_one_takes_back_what_it_matched_too_early() {
    let mut small = Tree::new();
    let id = "9f1c2d4e-5a6b-4c7d-8e9f-000000000001";
    album(&mut small, "A", "Single", id, &[71]);
    let mut rig = rig_of(&small);
    scrobble(&rig, "Moss Arcade", "Song 1 1");
    let large = rig.add_root("large");
    let mut tree = five_albums();
    let tags = [
        ("TIT2", "Song 1 1"),
        ("TPE1", "Moss Arcade"),
        ("TALB", "Album 6"),
        ("TRCK", "1"),
    ];
    tree.insert(
        "Moss Arcade/Album 6/1.wav".to_owned(),
        wav_of(20_000, 99, &tags),
    );
    write_in(&rig.scratch.path().join("large"), &tree);
    let (run, row) = rig.start(settings(4));
    let queued = rig.queue(&large);
    carry_on(&mut rig, run, row, |_| {});
    let mut run = rig.claim(settings(4));
    while !run.in_match_phase() {
        run.prepare(&AtomicBool::new(false), &mut |_| {}).unwrap();
        run.commit(&rig.library).unwrap();
        run.save_progress(&rig.server).unwrap();
    }
    assert_eq!(rig.one(BOUND), "1");
    let ended = rig.server.finish_job(queued, JobState::Canceled, None);
    ended.unwrap();
    rig.try_scan(&large, settings(4)).unwrap();
    assert_eq!(rig.one(BOUND), "0", "either song could be meant");
}

/// All is read and shown, and only the plays are still to be matched.
#[test]
fn scan_after_a_cancelled_one_matches_the_plays_it_left() {
    let mut rig = rig_of(&five_albums());
    scrobble(&rig, "Moss Arcade", "Song 1 1");
    let (mut run, row) = rig.start(AT_ONCE);
    while !run.in_match_phase() {
        run.prepare(&AtomicBool::new(false), &mut |_| {}).unwrap();
        run.commit(&rig.library).unwrap();
        run.save_progress(&rig.server).unwrap();
    }
    let ended = rig.server.finish_job(row, JobState::Canceled, None);
    ended.unwrap();
    assert_eq!(rig.one(BOUND), "0");
    scan(&mut rig, AT_ONCE);
    assert_eq!(rig.one(BOUND), "1");
}

/// Every album shown, by its folder and the files it is shown with.
fn albums(rig: &Rig) -> BTreeMap<String, BTreeSet<String>> {
    let files = rig.rows(
        "SELECT si.provider_key FROM placement p JOIN source_item si ON si.id = p.source_item_id",
    );
    let mut albums: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for file in files {
        let (folder, _) = file.rsplit_once('/').unwrap();
        let folder = folder.split("/CD").next().unwrap();
        albums
            .entry(folder.to_owned())
            .or_default()
            .insert(file.clone());
    }
    albums
}

fn tracks(rig: &Rig) -> BTreeSet<String> {
    let rows = rig.rows(
        "SELECT si.provider_key, e.public_uuid, r.public_uuid FROM placement p
         JOIN source_item si ON si.id = p.source_item_id
         JOIN entity e ON e.id = p.track_id JOIN entity r ON r.id = p.release_id",
    );
    rows.into_iter().collect()
}

/// Five albums of four files, the first and every other on two discs in
/// folders of their own.
fn five_albums() -> Tree {
    five_albums_by(None)
}

/// The same, whose files say that this is their artist's MusicBrainz ID.
fn five_albums_by(artist: Option<&str>) -> Tree {
    let artist = artist.map(|id| format!("MusicBrainz Artist Id\0{id}"));
    let mut tree = Tree::new();
    for album in 1..=5_u16 {
        for track in 1..=4_u16 {
            let disc = if album % 2 == 1 {
                format!("CD{}/", 1 + track % 2)
            } else {
                String::new()
            };
            let (title, song) = (format!("Album {album}"), format!("Song {album} {track}"));
            let number = track.to_string();
            let mut tags = vec![
                ("TIT2", song.as_str()),
                ("TPE1", "Moss Arcade"),
                ("TALB", title.as_str()),
                ("TRCK", number.as_str()),
            ];
            tags.extend(artist.as_ref().map(|id| ("TXXX", id.as_str())));
            let path = format!("Moss Arcade/{title}/{disc}{track}.wav");
            tree.insert(path, wav(album * 10 + track, &tags));
        }
    }
    tree
}

#[test]
fn only_whole_albums_are_shown_and_keep_their_ids() {
    let mut rig = rig_of(&five_albums());
    let (mut run, _) = rig.start(settings(6));
    let stop = AtomicBool::new(false);
    let mut seen = Vec::new();
    loop {
        run.prepare(&stop, &mut |_| {}).unwrap();
        if run.commit(&rig.library).unwrap().is_some() {
            break;
        }
        let albums = albums(&rig);
        assert!(albums.values().all(|files| files.len() == 4), "{albums:?}");
        if seen.last().is_none_or(|(count, _)| *count < albums.len()) {
            seen.push((albums.len(), tracks(&rig)));
        }
    }
    let counts: Vec<usize> = seen.iter().map(|(count, _)| *count).collect();
    assert_eq!(counts, [0, 1, 2, 3, 4, 5]);
    let last = tracks(&rig);
    for (count, tracks) in seen {
        assert!(tracks.is_subset(&last), "{count} albums");
    }
}

/// Every batch ends between two albums, whether or not it is shown.
#[test]
fn only_whole_albums_are_recorded() {
    for show_files in [1, usize::MAX] {
        let mut rig = rig_of(&five_albums());
        let settings = ScanSettings {
            show_files,
            ..settings(6)
        };
        let (run, row) = rig.start(settings);
        carry_on(&mut rig, run, row, |rig| {
            let files = rig.one("SELECT count(*) FROM source_item");
            assert_eq!(files.parse::<usize>().unwrap() % 4, 0, "{files} files");
        });
    }
}

/// Two albums of one name share songs, and the second has a folder that sorts among
/// its files by name. Wherever a first scan is cancelled, a correction of the first is
/// not on the second when the next scan has read it.
#[test]
fn correction_after_a_cancelled_scan_stays_on_its_album() {
    let id = |n: u16| format!("{n}f1c2d4e-5a6b-4c7d-8e9f-000000000001");
    let hits = "Greatest Hits";
    let first: Vec<u16> = (1..=10).collect();
    let second = [1, 2, 3, 31, 32, 33, 34, 35, 36, 37];
    let named = |song: u16| format!("{} {song}", if song < 33 { "Dawn" } else { "Rain" });
    let by_number = |song: u16| song.to_string();
    let layouts: [(&str, &dyn Fn(u16) -> String); 2] = [("32kHz", &by_number), ("Live", &named)];
    for (inner, name) in layouts {
        let mut tree = Tree::new();
        album(&mut tree, "A", hits, &id(9), &first);
        album(&mut tree, "B", hits, &id(1), &second);
        for song in second {
            let file = tree.remove(&format!("B/{song}.wav")).unwrap();
            tree.insert(format!("B/{}.wav", name(song)), file);
        }
        let inner = format!("B/{inner}");
        album(&mut tree, &inner, "Bonus", &id(3), &[41]);
        album(&mut tree, "C", "Filler", &id(2), &[21, 22, 23]);
        for (cut, show_files) in [(2, 1), (2, usize::MAX), (3, 1), (3, usize::MAX)] {
            let mut rig = rig_of(&tree);
            let settings = ScanSettings {
                show_files,
                ..settings(15)
            };
            let (mut run, row) = rig.start(settings);
            for _ in 0..cut {
                run.prepare(&AtomicBool::new(false), &mut |_| {}).unwrap();
                run.commit(&rig.library).unwrap();
                run.save_progress(&rig.server).unwrap();
            }
            let ended = rig.server.finish_job(row, JobState::Canceled, None);
            ended.unwrap();
            rig.library.catch_up_catalog_unbounded().unwrap();
            correct(&rig, "A/5.wav");
            scan(&mut rig, settings);
            let years = |of: &str| {
                rig.rows(&format!(
                    "SELECT DISTINCT g.display_first_year FROM placement p
                     JOIN source_item si ON si.id = p.source_item_id
                     JOIN release_group g ON g.id = p.release_group_id
                     WHERE si.provider_key LIKE '{of}/%'"
                ))
            };
            assert_eq!(years("A"), ["1971"], "{inner}, cut {cut}");
            assert!(!years("B").contains(&"1971".to_owned()), "{inner}, {cut}");
        }
    }
}

#[test]
fn later_scan_shows_nothing_early() {
    let mut rig = rig_of(&five_albums());
    scan(&mut rig, AT_ONCE);
    let more = five_albums().into_iter();
    let more = more
        .flat_map(|(path, bytes)| (0..8).map(move |n| (format!("More {n}/{path}"), bytes.clone())));
    write(&mut rig, &more.collect());
    scan(&mut rig, settings(4));
    assert_eq!(shown_early(&rig), 0);
}

#[test]
fn scan_after_one_that_failed_is_the_first() {
    let mut rig = rig_of(&five_albums());
    let (mut run, row) = rig.start(settings(4));
    let stop = AtomicBool::new(false);
    for _ in 0..2 {
        run.prepare(&stop, &mut |_| {}).unwrap();
        run.commit(&rig.library).unwrap();
        run.save_progress(&rig.server).unwrap();
    }
    assert_eq!(shown_early(&rig), 1);
    let failure = Some("its folder is offline".to_owned());
    rig.server
        .finish_job(row, JobState::Failed, failure)
        .unwrap();
    scan(&mut rig, settings(4));
    assert!(shown_early(&rig) > 1);
}

#[test]
fn folders_added_together_are_both_shown_early() {
    let mut small = Tree::new();
    let id = "9f1c2d4e-5a6b-4c7d-8e9f-000000000001";
    album(&mut small, "A", "Single", id, &[71]);
    let mut rig = rig_of(&small);
    let other = rig.add_root("other");
    write_in(&rig.scratch.path().join("other"), &five_albums());
    let (run, row) = rig.start(settings(4));
    let queued = rig.queue(&other);
    carry_on(&mut rig, run, row, |_| {});
    let before = shown_early(&rig);
    let run = rig.claim(settings(4));
    assert_eq!(run.job().id, queued);
    carry_on(&mut rig, run, queued, |_| {});
    assert!(shown_early(&rig) > before);
}

#[test]
fn scan_cut_off_anywhere_ends_as_one_that_was_not() {
    let settings = settings(3);
    let mut whole = rig_of(&five_albums());
    scan(&mut whole, settings);
    let stop = AtomicBool::new(false);
    for cut in 1.. {
        let mut rig = rig_of(&five_albums());
        let (mut run, _) = rig.start(settings);
        let mut is_done = false;
        // The last commit's checkpoint is not saved.
        for commit in 1..=cut {
            run.prepare(&stop, &mut |_| {}).unwrap();
            is_done = run.commit(&rig.library).unwrap().is_some();
            if is_done {
                break;
            }
            if commit < cut {
                run.save_progress(&rig.server).unwrap();
            }
        }
        if is_done {
            assert!(cut > 10, "the scan was cut off on the way: {cut}");
            return;
        }
        drop(run);
        // As the server does when it starts.
        rig.library.catch_up_catalog_unbounded().unwrap();
        rig.resume(settings).unwrap();
        let live = |rig: &Rig| rig.rows("SELECT provider_key FROM source_item ORDER BY 1");
        assert_eq!(live(&rig), live(&whole), "{cut}");
        assert_eq!(catalog(&rig), catalog(&whole), "{cut}");
        assert_eq!(emptied(&rig), 0, "{cut}");
    }
}

#[test]
fn files_changed_while_it_reads_are_left_to_the_next_scan() {
    let (gone, retagged) = (
        "Moss Arcade/Album 1/CD2/1.wav",
        "Moss Arcade/Album 1/CD1/2.wav",
    );
    let changed = |settings: ScanSettings| {
        let mut rig = rig_of(&five_albums());
        let (mut run, row) = rig.start(settings);
        let stop = AtomicBool::new(false);
        let recorded = |rig: &Rig| rig.one("SELECT count(*) >= 4 FROM source_item") == "1";
        while !recorded(&rig) {
            run.prepare(&stop, &mut |_| {}).unwrap();
            run.commit(&rig.library).unwrap();
        }
        std::fs::remove_file(rig.root().join(gone)).unwrap();
        let tags = [
            ("TIT2", "Other"),
            ("TPE1", "Moss Arcade"),
            ("TALB", "Album 1"),
        ];
        std::fs::write(rig.root().join(retagged), wav(12, &tags)).unwrap();
        rig.stamp(&rig.root().join(retagged));
        loop {
            run.prepare(&stop, &mut |_| {}).unwrap();
            if run.commit(&rig.library).unwrap().is_some() {
                break;
            }
        }
        rig.server
            .finish_job(row, JobState::Succeeded, None)
            .unwrap();
        scan(&mut rig, settings);
        rig
    };
    let (parts, whole) = (changed(settings(4)), changed(AT_ONCE));
    assert!(shown_early(&parts) > 0);
    assert_eq!(catalog(&parts), catalog(&whole));
}
