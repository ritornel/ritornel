//! Showing albums while a scan that only adds files still reads: what is
//! shown on the way, and that the library ends as if it had been shown once.
//! See "Recording resolution" in docs/internals/identity.md.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::proposal_tests::id3;
use crate::scan_tests::Rig;
use crate::{CATALOG_PROJECT_METHOD, Error, JobState, JobStop, OsEntropy, ScanSettings};

/// Shown once, at the end.
const AT_ONCE: ScanSettings = ScanSettings {
    show_files: usize::MAX,
    ..settings(10_000)
};

const fn settings(batch_files: usize) -> ScanSettings {
    ScanSettings {
        batch_files,
        threads: 2,
        show_files: 1,
        staged_bytes: 64 << 20,
        fail_after_step: None,
    }
}

/// A short WAV of the audio `seed` makes, tagged after it.
fn wav(seed: u16, tags: &[(&str, &str)]) -> Vec<u8> {
    let samples: Vec<u8> = (0..400_u16)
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
struct Dice(u64);

impl Dice {
    fn below(&mut self, sides: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % sides
    }
}

type Tree = BTreeMap<String, Vec<u8>>;

/// Albums of every layout, in a tree the dice choose: by artists whose ID only
/// some files give, in one folder, on discs in folders of their own, of various artists, as a second edition or
/// a copy elsewhere, with a file that is not audio, and files on none.
fn tree(dice: &mut Dice) -> Tree {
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

fn rig_of(tree: &Tree) -> Rig {
    let mut rig = Rig::with_entropy(Arc::new(OsEntropy));
    write(&mut rig, tree);
    rig
}

fn write(rig: &mut Rig, tree: &Tree) {
    for (path, bytes) in tree {
        let to = rig.root().join(path);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::write(&to, bytes).unwrap();
    }
}

fn scan(rig: &mut Rig, settings: ScanSettings) {
    let source = rig.main.clone();
    rig.try_scan(&source, settings).unwrap();
}

/// How often what was read was shown before the scan's end.
fn shown_early(rig: &Rig) -> usize {
    let sql =
        format!("SELECT count(*) FROM library_revision WHERE method = '{CATALOG_PROJECT_METHOD}'");
    rig.one(&sql).parse().unwrap()
}

/// The catalog without its keys: which files share each entity, every value
/// it shows, and the files that founded it.
fn catalog(rig: &Rig) -> Vec<String> {
    let first = |column: &str| {
        format!(
            "(SELECT min(o.provider_key)
              FROM placement s JOIN source_item o ON o.id = s.source_item_id
              WHERE s.{column} = p.{column})"
        )
    };
    let mut all = rig.rows(&format!(
        "SELECT 'placement', si.provider_key, {}, {}, {}, {},
                p.method, p.needs_review, p.across_albums
         FROM source_item si LEFT JOIN placement p ON p.source_item_id = si.id
         ORDER BY si.provider_key",
        first("recording_id"),
        first("track_id"),
        first("release_id"),
        first("release_group_id"),
    ));
    all.extend(rig.rows(
        "SELECT 'credit', si.provider_key, n.position, a.display_name, k.key_kind, k.key_value
         FROM placement p JOIN source_item si ON si.id = p.source_item_id
         JOIN track t ON t.id = p.track_id
         JOIN artist_credit_name n ON n.artist_credit_id = t.display_artist_credit_id
         LEFT JOIN entity_successor s ON s.entity_id = n.artist_id
         JOIN artist a ON a.id = coalesce(s.successor_id, n.artist_id)
         LEFT JOIN artist_key k ON k.artist_id = a.id
         ORDER BY si.provider_key, n.position, k.key_kind, k.key_value",
    ));
    for table in ["artist", "recording", "release_group", "release", "track"] {
        let columns = rig.rows(&format!(
            "SELECT name FROM pragma_table_info('{table}')
             WHERE name NOT IN ('id', 'rev', 'public_uuid', 'tile_key')
               AND name NOT LIKE '%\\_id' ESCAPE '\\'"
        ));
        let live = match table {
            "artist" => "id NOT IN (SELECT entity_id FROM entity_successor)".to_owned(),
            _ => format!("id IN (SELECT {table}_id FROM placement)"),
        };
        let columns = columns.join(", ");
        let mut rows = rig.rows(&format!(
            "SELECT '{table}', {columns} FROM {table} WHERE {live}"
        ));
        rows.sort();
        all.extend(rows);
    }
    all
}

/// Each entity's founding files, the entity named by the first of them.
fn founders(rig: &Rig) -> BTreeSet<String> {
    let rows = rig.rows(
        "SELECT e.kind, min(si.provider_key) OVER (PARTITION BY e.id), si.provider_key
         FROM entity_origin_memory m JOIN entity e ON e.id = m.entity_id
         JOIN source_item si ON si.id = m.source_item_id",
    );
    rows.into_iter().collect()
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
    let (mut early, mut alike, mut wrong) = (0, 0, Vec::new());
    for seed in 1..=24_u64 {
        let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let tree = tree(&mut dice);
        let mut whole = rig_of(&tree);
        scan(&mut whole, AT_ONCE);
        assert_eq!(shown_early(&whole), 0);
        let mut parts = rig_of(&tree);
        let batch_files = 1 + dice.below(12) as usize;
        scan(&mut parts, settings(batch_files));
        assert!(parts.library.plan().unwrap().is_none(), "seed {seed}");
        early += shown_early(&parts);
        let (mut one, mut other) = (catalog(&parts), catalog(&whole));
        if emptied(&parts) == 0 {
            alike += 1;
            one.extend(founders(&parts));
            other.extend(founders(&whole));
        }
        if one != other {
            wrong.push((seed, batch_files, differing(&one, &other)));
        }
    }
    assert!(wrong.is_empty(), "{} trees differ: {wrong:#?}", wrong.len());
    assert!(early > 12, "albums were shown early: {early}");
    assert!(alike > 12, "most trees join no two albums: {alike}");
}

/// Two editions of an album, the second read once the first is shown.
fn editions() -> Tree {
    let mut tree = Tree::new();
    for (folder, album) in [("A", "Tin Weather"), ("Z", "Tin Weather (Deluxe)")] {
        for track in 1..=3_u16 {
            let (song, number) = (format!("Song {track}"), track.to_string());
            let tags = [
                ("TIT2", song.as_str()),
                ("TPE1", "Moss Arcade"),
                ("TALB", album),
                ("TRCK", number.as_str()),
            ];
            tree.insert(format!("{folder}/{track}.wav"), wav(track, &tags));
        }
    }
    tree
}

#[test]
fn files_of_one_scan_found_what_they_share() {
    let mut whole = rig_of(&editions());
    scan(&mut whole, AT_ONCE);
    let mut parts = rig_of(&editions());
    scan(&mut parts, settings(3));
    assert_eq!(shown_early(&parts), 1);
    assert_eq!(founders(&parts), founders(&whole));
    // Another scan's files join what this one made, and found none of it.
    let founded = founders(&whole);
    let more: Tree = editions()
        .into_iter()
        .filter(|(path, _)| path.starts_with('A'))
        .map(|(path, bytes)| (format!("Later/{path}"), bytes))
        .collect();
    write(&mut whole, &more);
    scan(&mut whole, settings(3));
    let shared = |row: &&String| row.starts_with("recording") && row.contains("Later");
    assert_eq!(founders(&whole).difference(&founded).find(shared), None);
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
            let tags = [
                ("TIT2", song.as_str()),
                ("TPE1", "Moss Arcade"),
                ("TALB", title.as_str()),
                ("TRCK", number.as_str()),
            ];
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
    // Not after four, as only one is still to come.
    assert_eq!(counts, [0, 1, 2, 5]);
    let last = tracks(&rig);
    for (count, tracks) in seen {
        assert!(tracks.is_subset(&last), "{count} albums");
    }
}

#[test]
fn little_added_to_much_is_shown_once() {
    let mut rig = rig_of(&five_albums());
    scan(&mut rig, AT_ONCE);
    let more: Tree = editions()
        .into_iter()
        .map(|(path, bytes)| (format!("More/{path}"), bytes))
        .collect();
    write(&mut rig, &more);
    scan(&mut rig, settings(1));
    assert_eq!(shown_early(&rig), 0);
}

#[test]
fn scan_that_may_find_moves_shows_nothing_early() {
    let mut rig = rig_of(&editions());
    scan(&mut rig, AT_ONCE);
    std::fs::rename(rig.root().join("A"), rig.root().join("Moved")).unwrap();
    write(&mut rig, &five_albums());
    scan(&mut rig, settings(2));
    assert_eq!(shown_early(&rig), 0);
}

#[test]
fn scan_cut_off_anywhere_ends_as_one_that_was_not() {
    let settings = settings(3);
    let mut whole = rig_of(&five_albums());
    scan(&mut whole, settings);
    let founded = founders(&whole);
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
        assert_eq!(catalog_but_times(&rig), catalog_but_times(&whole), "{cut}");
        assert_eq!(emptied(&rig), 0, "{cut}");
        assert!(founders(&rig).is_subset(&founded), "{cut}");
    }
}

/// [`catalog`] without its artists, recordings and albums, whose times are of
/// the scan that made them.
fn catalog_but_times(rig: &Rig) -> Vec<String> {
    let rows = catalog(rig).into_iter();
    rows.filter(|row| row.starts_with("placement")).collect()
}

#[test]
fn cancelled_scan_keeps_what_it_showed() {
    let mut rig = rig_of(&five_albums());
    let (run, row) = rig.start(settings(4));
    let cancel = rig.server.job_cancel(row, Arc::default()).unwrap();
    let mut run = run.with_cancel(cancel);
    let stop = AtomicBool::new(false);
    // One album is shown, and the next is read.
    while shown_early(&rig) == 0 {
        run.prepare(&stop, &mut |_| {}).unwrap();
        run.commit(&rig.library).unwrap();
        run.save_progress(&rig.server).unwrap();
    }
    run.prepare(&stop, &mut |_| {}).unwrap();
    run.commit(&rig.library).unwrap();
    let before = tracks(&rig);
    assert_eq!(before.len(), 4);
    rig.cancel();
    run.prepare(&stop, &mut |_| {}).unwrap();
    let stopped = run.commit(&rig.library);
    assert!(
        matches!(stopped, Err(Error::JobStopped(JobStop::Cancelled))),
        "{stopped:?}"
    );
    assert_eq!(tracks(&rig), before);
    rig.server
        .finish_job(row, JobState::Canceled, None)
        .unwrap();
    scan(&mut rig, settings(4));
    assert!(before.is_subset(&tracks(&rig)));
    let mut whole = rig_of(&five_albums());
    scan(&mut whole, AT_ONCE);
    assert_eq!(catalog_but_times(&rig), catalog_but_times(&whole));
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
