//! Layouts from invented sidecars: every kind of log and encoding, a
//! pregap, a data session, a whole-disc image, and layouts that disagree.

use super::*;

/// MusicBrainz's worked example: six tracks.
const SPEC_STARTS: [u64; 6] = [0, 15213, 32164, 46442, 63264, 80339];
const SPEC_LEAD_OUT: u64 = 95312;
const SPEC_ID: &str = "49HHV7Eb8UKF3aQiNmu1GR8vKTY-";

fn spec() -> Toc {
    Toc {
        starts: SPEC_STARTS.to_vec(),
        lead_out: SPEC_LEAD_OUT,
    }
}

/// The length of each track of a layout, in sectors.
fn lengths(toc: &Toc) -> Vec<u64> {
    let ends = toc
        .starts
        .iter()
        .skip(1)
        .chain(std::iter::once(&toc.lead_out));
    toc.starts.iter().zip(ends).map(|(a, b)| b - a).collect()
}

fn item_key(id: i64) -> SourceItemKey {
    SourceItemKey::from_raw(id)
}

fn rev_key(id: i64) -> SidecarRevisionKey {
    SidecarRevisionKey::from_raw(id)
}

/// A folder of files with the spec's lengths, named `01 Track.flac` on.
fn spec_files() -> Vec<AudioFile> {
    lengths(&spec())
        .into_iter()
        .zip(1..)
        .map(|(sectors, n)| AudioFile {
            item: item_key(100 + n as i64),
            name: format!("{n:02} Track {n}.flac"),
            track: Some(n),
            title: Some(format!("Track {n}")),
            sectors: Some(sectors),
            present: true,
        })
        .collect()
}

fn sidecar(revision: i64, name: &str, text: &str) -> Sidecar {
    Sidecar {
        revision: rev_key(revision),
        name: name.to_owned(),
        bytes: text.as_bytes().to_vec(),
    }
}

/// An EAC-style table of the spec's layout, with this many sectors added
/// to every row.
fn eac_table(shift: u64) -> String {
    let toc = spec();
    let mut text = String::from(
        "Exact Audio Copy V1.6 from 23. October 2020\n\nTOC of the extracted CD\n\n     Track |   Start  |  Length  | Start sector | End sector \n    ---------------------------------------------------------\n",
    );
    for (n, (start, length)) in (1..).zip(toc.starts.iter().zip(lengths(&toc))) {
        text.push_str(&format!(
            "        {n:>2}  |  0:00.00 |  0:00.00 |    {:>6}    |   {:>6}   \n",
            start + shift,
            start + shift + length - 1
        ));
    }
    text
}

fn one(folder: &str, files: Vec<AudioFile>, sidecars: Vec<(&str, Sidecar)>) -> Vec<Layout> {
    let mut by_folder: BTreeMap<String, Vec<Sidecar>> = BTreeMap::new();
    for (path, sidecar) in sidecars {
        by_folder.entry(path.to_owned()).or_default().push(sidecar);
    }
    let found = layouts(
        &[Folder {
            path: folder.to_owned(),
            files,
        }],
        &by_folder,
    );
    found
        .into_iter()
        .flat_map(|folder| folder.layouts)
        .collect()
}

#[test]
fn the_worked_disc_id_is_reproduced() {
    assert_eq!(spec().disc_id().as_deref(), Some(SPEC_ID));
}

#[test]
fn a_layout_no_cd_can_have_has_no_disc_id() {
    let empty = Toc {
        starts: vec![],
        lead_out: 10,
    };
    let backwards = Toc {
        starts: vec![0, 500, 400],
        lead_out: 1000,
    };
    let past_the_end = Toc {
        starts: vec![0, 1000],
        lead_out: 1000,
    };
    let too_many = Toc {
        starts: (0..100).map(|n| n * 100).collect(),
        lead_out: 100_000,
    };
    for toc in [empty, backwards, past_the_end, too_many] {
        assert_eq!(toc.disc_id(), None, "{toc:?}");
    }
}

#[test]
fn a_length_cut_to_the_millisecond_gives_back_its_sectors() {
    for n in [1, 2, 3, 14_953, 15_213, 95_312, 330_000] {
        let ms = n * 588 * 1000 / 44_100;
        assert_eq!(sectors(ms, 44_100, 2, true), Some(n), "{n}");
    }
    // Most lengths that are not whole sectors are seen not to be.
    assert_eq!(sectors(14, 44_100, 2, true), None);
    // Only lossless stereo at 44.1 kHz is a CD's.
    assert_eq!(sectors(13, 48_000, 2, true), None);
    assert_eq!(sectors(13, 44_100, 1, true), None);
    assert_eq!(sectors(13, 44_100, 2, false), None);
}

#[test]
fn an_eac_log_in_utf16_gives_the_layout_and_places_each_file() {
    let text = eac_table(0);
    let mut bytes = vec![0xFF, 0xFE];
    bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    let found = one(
        "Artist/Album",
        spec_files(),
        vec![(
            "Artist/Album",
            Sidecar {
                revision: rev_key(7),
                name: "Album.log".to_owned(),
                bytes,
            },
        )],
    );
    assert_eq!(found.len(), 1);
    let layout = &found[0];
    assert_eq!(layout.disc_id, SPEC_ID);
    assert_eq!(layout.found, vec![(Method::Log, rev_key(7))]);
    assert_eq!(layout.tracks, (101..=106).map(item_key).collect::<Vec<_>>());
    assert!(!layout.provisional);
    assert_eq!(layout.whole_file, None);
}

#[test]
fn a_log_in_utf16_big_endian_and_in_windows_1252_reads_too() {
    let text = eac_table(0).replace("Exact Audio Copy", "Exact Audio Copy — Café");
    let mut big = vec![0xFE, 0xFF];
    big.extend(text.encode_utf16().flat_map(u16::to_be_bytes));
    assert_eq!(decode(&big), text);
    // Windows-1252: é is E9 and — is 97.
    let latin: Vec<u8> = text
        .chars()
        .map(|c| match c {
            'é' => 0xE9,
            '—' => 0x97,
            c => c as u8,
        })
        .collect();
    assert_eq!(decode(&latin), text);
    let found = one(
        "a",
        spec_files(),
        vec![(
            "a",
            Sidecar {
                revision: rev_key(1),
                name: "rip.log".to_owned(),
                bytes: latin,
            },
        )],
    );
    assert_eq!(found[0].disc_id, SPEC_ID);
}

#[test]
fn an_xld_log_in_a_text_file_is_a_sidecar_and_a_text_file_that_is_not_is_not() {
    let xld = eac_table(0).replace(
        "Exact Audio Copy V1.6",
        "X Lossless Decoder version 20230627",
    );
    assert!(keeps("rip.txt", xld.as_bytes()));
    assert!(!keeps("lyrics.txt", b"la la la"));
    assert!(keeps("notes.cue", b"anything"));
    assert!(!keeps("cover.jpg", b"jpeg"));
    assert!(!keeps(
        "huge.log",
        &vec![b'a'; SIDECAR_MAX_BYTES as usize + 1]
    ));
    let found = one("a", spec_files(), vec![("a", sidecar(3, "rip.txt", &xld))]);
    assert_eq!(found[0].found, vec![(Method::Log, rev_key(3))]);
}

#[test]
fn a_log_of_an_enhanced_cd_ends_the_audio_before_the_data_session() {
    let mut text = eac_table(0);
    let data_start = SPEC_LEAD_OUT + 11_400;
    text.push_str(&format!(
        "         7  |  0:00.00 |  0:00.00 |    {data_start}    |   {}   \n",
        data_start + 5000
    ));
    let found = one("a", spec_files(), vec![("a", sidecar(1, "a.log", &text))]);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].disc_id, SPEC_ID);
}

#[test]
fn a_cdda2wav_log_gives_its_table() {
    let toc = spec();
    let mut text = String::from("cdda2wav version 3.02\nTable of Contents: starting sectors\n");
    for (n, start) in (1..).zip(&toc.starts) {
        text.push_str(&format!("  {n}.(    {start}),"));
    }
    text.push_str(&format!(" lead-out({})\n", toc.lead_out));
    let found = one(
        "a",
        spec_files(),
        vec![("a", sidecar(1, "audio.log", &text))],
    );
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].disc_id, SPEC_ID);
}

/// A CUE sheet of one file per track, with each track's INDEX 01 at its
/// file's start.
fn cue_per_track(files: &[AudioFile]) -> String {
    let mut text = String::from("PERFORMER \"Someone\"\nTITLE \"An Album\"\n");
    for (n, file) in (1..).zip(files) {
        text.push_str(&format!(
            "FILE \"{}\" WAVE\n  TRACK {n:02} AUDIO\n    INDEX 01 00:00:00\n",
            file.name.replace(".flac", ".wav")
        ));
    }
    text
}

#[test]
fn a_cue_sheet_and_the_files_exact_lengths_give_the_layout() {
    let files = spec_files();
    let found = one(
        "a",
        files.clone(),
        vec![("a", sidecar(4, "a.cue", &cue_per_track(&files)))],
    );
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].disc_id, SPEC_ID);
    assert_eq!(found[0].found, vec![(Method::Cue, rev_key(4))]);
}

#[test]
fn a_pregap_the_sheet_declares_and_no_file_holds_is_added() {
    let files = spec_files();
    let toc = spec();
    let mut text = String::new();
    for (n, file) in (1..).zip(&files) {
        text.push_str(&format!(
            "FILE \"{}\" WAVE\n  TRACK {n:02} AUDIO\n",
            file.name
        ));
        if n == 3 {
            // A pregap the sheet declares, which no file holds.
            text.push_str("    PREGAP 00:02:00\n");
        }
        text.push_str("    INDEX 01 00:00:00\n");
    }
    // With the pregap declared, every track from the third on starts two
    // seconds later.
    let expected = Toc {
        starts: toc
            .starts
            .iter()
            .enumerate()
            .map(|(i, s)| if i >= 2 { s + 150 } else { *s })
            .collect(),
        lead_out: toc.lead_out + 150,
    };
    let found = one("a", files.clone(), vec![("a", sidecar(1, "a.cue", &text))]);
    assert_eq!(found[0].toc, expected);
}

#[test]
fn a_pregap_kept_at_the_end_of_the_file_before_leaves_the_tracks_where_the_drive_put_them() {
    // EAC's sheet for gaps appended to the previous track: track 2's
    // INDEX 00 is in track 1's file, and its INDEX 01 starts its own.
    let files = spec_files();
    let mut text = String::new();
    for (n, file) in (1..).zip(&files) {
        text.push_str(&format!("FILE \"{}\" WAVE\n", file.name));
        if n == 1 {
            text.push_str("  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n");
        } else {
            text.push_str("    INDEX 01 00:00:00\n");
        }
        if n < 6 {
            let length = file.sectors.unwrap();
            let gap = length - 150;
            let (m, s, f) = (gap / 75 / 60, gap / 75 % 60, gap % 75);
            text.push_str(&format!(
                "  TRACK {:02} AUDIO\n    INDEX 00 {m:02}:{s:02}:{f:02}\n",
                n + 1
            ));
        }
    }
    let found = one("a", files, vec![("a", sidecar(1, "a.cue", &text))]);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].disc_id, SPEC_ID);
    assert_eq!(found[0].tracks.len(), 6);
}

#[test]
fn a_cue_sheet_of_an_enhanced_cd_ends_at_its_data_track() {
    let files = spec_files();
    let mut text = cue_per_track(&files);
    let last = files.last().unwrap().sectors.unwrap();
    let (m, s, f) = (last / 75 / 60, last / 75 % 60, last % 75);
    text.push_str(&format!(
        "  TRACK 07 MODE1/2352\n    INDEX 00 {m:02}:{s:02}:{f:02}\n    INDEX 01 {m:02}:{s:02}:{f:02}\n"
    ));
    // A CDDB ID that counts the data track as a seventh.
    let cddb = format!("REM DISCID {}{:02x}\n", &spec().cddb()[..6], 7);
    text.insert_str(0, &cddb);
    let found = one("a", files, vec![("a", sidecar(1, "a.cue", &text))]);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].disc_id, SPEC_ID);
    assert!(!found[0].provisional);
}

#[test]
fn a_cue_sheet_whose_cddb_id_disagrees_is_provisional() {
    let files = spec_files();
    let text = format!("REM DISCID 0badf00d\n{}", cue_per_track(&files));
    let found = one("a", files.clone(), vec![("a", sidecar(1, "a.cue", &text))]);
    assert_eq!(found.len(), 1);
    assert!(found[0].provisional);
    // And one whose ID agrees is not.
    let text = format!("REM DISCID {}\n{}", spec().cddb(), cue_per_track(&files));
    let found = one("a", files, vec![("a", sidecar(1, "a.cue", &text))]);
    assert!(!found[0].provisional);
}

#[test]
fn a_whole_disc_image_and_its_cue_sheet_give_the_layout() {
    let file = AudioFile {
        item: item_key(9),
        name: "Album.flac".to_owned(),
        track: None,
        title: None,
        sectors: Some(SPEC_LEAD_OUT),
        present: true,
    };
    let mut text = String::from("FILE \"Album.wav\" WAVE\n");
    for (n, start) in (1..).zip(&SPEC_STARTS) {
        let (m, s, f) = (start / 75 / 60, start / 75 % 60, start % 75);
        text.push_str(&format!(
            "  TRACK {n:02} AUDIO\n    INDEX 01 {m:02}:{s:02}:{f:02}\n"
        ));
    }
    let found = one("a", vec![file], vec![("a", sidecar(1, "Album.cue", &text))]);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].disc_id, SPEC_ID);
    assert_eq!(found[0].whole_file, Some(item_key(9)));
    assert!(found[0].tracks.is_empty());
}

#[test]
fn a_drive_log_and_gap_stripped_files_give_two_layouts_of_one_disc() {
    // The files lost the drive's gaps: each is 100 sectors shorter, so the
    // log's layout and the files' disagree.
    let mut files = spec_files();
    for file in &mut files {
        file.sectors = file.sectors.map(|n| n - 100);
    }
    let found = one(
        "a",
        files.clone(),
        vec![
            ("a", sidecar(1, "a.log", &eac_table(0))),
            ("a", sidecar(2, "a.cue", &cue_per_track(&files))),
        ],
    );
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].disc_id, SPEC_ID);
    assert_eq!(found[0].found, vec![(Method::Log, rev_key(1))]);
    assert!(found[0].tracks.is_empty(), "the log's lengths fit no file");
    assert_ne!(found[1].disc_id, SPEC_ID);
    assert_eq!(found[1].found, vec![(Method::Cue, rev_key(2))]);
    assert_eq!(found[1].tracks.len(), 6);
}

#[test]
fn a_log_and_a_cue_sheet_that_agree_are_one_layout_found_twice() {
    let files = spec_files();
    let found = one(
        "a",
        files.clone(),
        vec![
            ("a", sidecar(1, "a.cue", &cue_per_track(&files))),
            ("a", sidecar(2, "a.log", &eac_table(0))),
        ],
    );
    assert_eq!(found.len(), 1);
    assert_eq!(
        found[0].found,
        vec![(Method::Log, rev_key(2)), (Method::Cue, rev_key(1))]
    );
}

#[test]
fn a_cue_sheet_of_renamed_files_is_matched_by_track_number() {
    let files = spec_files();
    let mut text = String::new();
    for n in 1..=6 {
        text.push_str(&format!(
            "FILE \"Someone - {n:02} - Track {n}.wav\" WAVE\n  TRACK {n:02} AUDIO\n    INDEX 01 00:00:00\n"
        ));
    }
    let found = one("a", files.clone(), vec![("a", sidecar(1, "a.cue", &text))]);
    assert_eq!(found[0].found, vec![(Method::RenamedCue, rev_key(1))]);
    assert_eq!(found[0].disc_id, SPEC_ID);
    // Titles that do not end the names it gave, and no CDDB ID: nothing.
    let mut wrong = files;
    for file in &mut wrong {
        file.title = Some("Something Else".to_owned());
    }
    assert!(one("a", wrong, vec![("a", sidecar(1, "a.cue", &text))]).is_empty());
}

#[test]
fn titles_end_names_from_the_start_of_a_word() {
    for (name, title) in [
        ("One.wav", "One"),
        ("01 One.wav", "One"),
        ("01 - One.wav", "one"),
        ("01_One.wav", "One"),
        ("Someone - 01 - What's One.wav", "What’s One"),
        ("01.\u{c9}t\u{e9}.wav", "E\u{301}te\u{301}"),
    ] {
        assert!(ends_in(stem(name), title), "{name} / {title}");
    }
    for (name, title) in [
        ("Stone.wav", "One"),
        ("Train.wav", "Rain"),
        ("Heart.wav", "Art"),
        // An accent apart from its letter does not end the word.
        ("Re\u{301}one.wav", "One"),
        ("One.wav", ""),
        ("One.wav", "!"),
    ] {
        assert!(!ends_in(stem(name), title), "{name} / {title}");
    }
}

/// The CDDB ID of an enhanced CD covers its data track, so the titles say
/// whose sheet it is, as they do where none is printed.
#[test]
fn renamed_cue_of_an_enhanced_cd_goes_by_its_titles() {
    let files = spec_files();
    let sheet = |cddb: &str, data: &str| {
        let mut text = format!("REM DISCID {cddb}\n");
        for n in 1..=6 {
            text.push_str(&format!(
                "FILE \"Someone - {n:02} - Track {n}.wav\" WAVE\n  \
                 TRACK {n:02} AUDIO\n    INDEX 01 00:00:00\n"
            ));
        }
        text + data
    };
    let found = |files: &[AudioFile], text: &str| {
        one("a", files.to_vec(), vec![("a", sidecar(1, "a.cue", text))])
    };
    let last = files.last().unwrap().sectors.unwrap();
    let (m, s, f) = (last / 75 / 60, last / 75 % 60, last % 75);
    let data = format!("  TRACK 07 MODE1/2352\n    INDEX 00 {m:02}:{s:02}:{f:02}\n");
    let enhanced = sheet("5a04f807", &data);
    let layouts = found(&files, &enhanced);
    assert_eq!(layouts.len(), 1);
    assert_eq!(layouts[0].found, vec![(Method::RenamedCue, rev_key(1))]);
    assert_eq!(layouts[0].disc_id, SPEC_ID);
    assert!(!layouts[0].provisional);
    // A count of another disc, and one that no data track explains.
    assert!(found(&files, &sheet("5a04f808", &data)).is_empty());
    assert!(found(&files, &sheet("5a04f807", "")).is_empty());
    let mut wrong = files;
    for file in &mut wrong {
        file.title = Some("Something Else".to_owned());
    }
    assert!(found(&wrong, &enhanced).is_empty());
}

#[test]
fn lengths_in_order_count_when_a_printed_accuraterip_id_agrees() {
    let files = spec_files();
    let bounds: Vec<u64> = SPEC_STARTS.iter().copied().chain([SPEC_LEAD_OUT]).collect();
    let first: u64 = bounds.iter().sum();
    let second: u64 = bounds.iter().zip(1..).map(|(n, i)| i * n.max(&1)).sum();
    let report = format!(
        "[CUETools log; Date: 1/2/2020]\nAccurateRip ID: {first:08x}-{second:08x}-560a5f07\n"
    );
    let found = one(
        "a",
        files.clone(),
        vec![("a", sidecar(5, "a.accurip", &report))],
    );
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].found, vec![(Method::AccurateRip, rev_key(5))]);
    assert_eq!(found[0].disc_id, SPEC_ID);
    // A report that prints another ID gives nothing.
    let other = one(
        "a",
        files,
        vec![(
            "a",
            sidecar(5, "a.accurip", "AccurateRip ID: 00000001-00000002-03"),
        )],
    );
    assert!(other.is_empty());
}

#[test]
fn sidecars_in_a_subfolder_without_audio_count_for_the_folder() {
    let found = one(
        "Album",
        spec_files(),
        vec![("Album/Misc", sidecar(1, "rip.log", &eac_table(0)))],
    );
    assert_eq!(found.len(), 1);
}

#[test]
fn a_log_above_two_disc_folders_counts_for_the_disc_it_fits() {
    // One log of two discs, in the folder above both: disc 2's table is
    // the spec's, disc 1's another.
    let mut other = String::new();
    for n in 0..3 {
        other.push_str(&format!(
            "  {} | 0:00.00 | 0:00.00 | {} | {}\n",
            n + 1,
            n * 1000,
            n * 1000 + 999
        ));
    }
    let log = format!("{other}\n\n{}", eac_table(0));
    let mut sidecars = BTreeMap::new();
    sidecars.insert("Set".to_owned(), vec![sidecar(1, "Set.log", &log)]);
    let disc1 = Folder {
        path: "Set/CD1".to_owned(),
        files: spec_files()
            .into_iter()
            .map(|f| AudioFile {
                sectors: Some(1),
                ..f
            })
            .collect(),
    };
    let disc2 = Folder {
        path: "Set/CD2".to_owned(),
        files: spec_files(),
    };
    let found = layouts(&[disc1, disc2], &sidecars);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].folder, "Set/CD2");
    assert_eq!(found[0].layouts[0].disc_id, SPEC_ID);
}

#[test]
fn parent_log_rejects_child_with_uncovered_audio_files() {
    let mut sidecars = BTreeMap::new();
    sidecars.insert("Set".to_owned(), vec![sidecar(1, "Set.log", &eac_table(0))]);

    let mut with_extra_lossless = spec_files();
    with_extra_lossless.push(AudioFile {
        item: item_key(99),
        name: "07 Bonus.flac".to_owned(),
        track: Some(7),
        title: Some("Bonus".to_owned()),
        sectors: Some(12_345),
        present: true,
    });

    let mut with_extra_lossy = spec_files();
    with_extra_lossy.push(AudioFile {
        item: item_key(100),
        name: "07 Bonus.mp3".to_owned(),
        track: Some(7),
        title: Some("Bonus".to_owned()),
        sectors: None,
        present: true,
    });

    let found = layouts(
        &[
            Folder {
                path: "Set/ExtraLossless".to_owned(),
                files: with_extra_lossless,
            },
            Folder {
                path: "Set/ExtraLossy".to_owned(),
                files: with_extra_lossy,
            },
        ],
        &sidecars,
    );
    assert!(found.is_empty());
}

#[test]
fn parent_log_accepts_whole_disc_image_alone() {
    let mut sidecars = BTreeMap::new();
    sidecars.insert("Set".to_owned(), vec![sidecar(1, "Set.log", &eac_table(0))]);
    let found = layouts(
        &[Folder {
            path: "Set/ImageOnly".to_owned(),
            files: vec![AudioFile {
                item: item_key(103),
                name: "Image.flac".to_owned(),
                track: None,
                title: None,
                sectors: Some(SPEC_LEAD_OUT),
                present: true,
            }],
        }],
        &sidecars,
    );
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].folder, "Set/ImageOnly");
    assert_eq!(found[0].layouts[0].whole_file, Some(item_key(103)));
}

#[test]
fn parent_log_rejects_prefix_table_on_longer_child_folder() {
    // Table 1 matches only the first 3 tracks of `spec_files()`; table 2
    // matches all 6. Only table 2 covers every audio file in the child folder.
    let mut prefix = String::new();
    for (index, window) in SPEC_STARTS[..4].windows(2).enumerate() {
        let start = window[0];
        let last = window[1] - 1;
        prefix.push_str(&format!(
            "  {} | 0:00.00 | 0:00.00 | {start} | {last}\n",
            index + 1,
        ));
    }
    let log = format!("{prefix}\n\n{}", eac_table(0));
    let mut sidecars = BTreeMap::new();
    sidecars.insert("Set".to_owned(), vec![sidecar(1, "Set.log", &log)]);
    let child = Folder {
        path: "Set/Disc".to_owned(),
        files: spec_files(),
    };
    let found = layouts(&[child], &sidecars);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].layouts.len(), 1);
    assert_eq!(found[0].layouts[0].disc_id, SPEC_ID);
    assert_eq!(found[0].layouts[0].tracks.len(), spec_files().len());
}

#[test]
fn parent_log_ignores_missing_uncovered_files_when_present_files_are_covered() {
    let mut sidecars = BTreeMap::new();
    sidecars.insert("Set".to_owned(), vec![sidecar(1, "Set.log", &eac_table(0))]);

    // 1. Deleted bonus track (`present: false`) does not block inheritance.
    let mut deleted_bonus = spec_files();
    deleted_bonus.push(AudioFile {
        item: item_key(200),
        name: "07 Bonus.flac".to_owned(),
        track: Some(7),
        title: Some("Bonus".to_owned()),
        sectors: Some(12_345),
        present: false,
    });

    // 2. Old MP3s replaced by FLACs under new names (`present: false` MP3 rows stay).
    let mut replaced = spec_files();
    for n in 1..=6u64 {
        replaced.push(AudioFile {
            item: item_key(300 + n as i64),
            name: format!("{n:02} Old.mp3"),
            track: Some(n),
            title: Some(format!("Old {n}")),
            sectors: None,
            present: false,
        });
    }

    // 3. One of the disc's own tracks temporarily missing still keeps its layout.
    let mut one_missing = spec_files();
    one_missing[1].present = false;

    // 4. Entire folder offline with an extra missing bonus track stays rejected.
    let mut all_missing_with_extra: Vec<AudioFile> = spec_files()
        .into_iter()
        .map(|f| AudioFile {
            present: false,
            ..f
        })
        .collect();
    all_missing_with_extra.push(AudioFile {
        item: item_key(400),
        name: "07 Bonus.flac".to_owned(),
        track: Some(7),
        title: Some("Bonus".to_owned()),
        sectors: Some(12_345),
        present: false,
    });

    let found = layouts(
        &[
            Folder {
                path: "Set/DeletedBonus".to_owned(),
                files: deleted_bonus,
            },
            Folder {
                path: "Set/Replaced".to_owned(),
                files: replaced,
            },
            Folder {
                path: "Set/OneMissing".to_owned(),
                files: one_missing,
            },
            Folder {
                path: "Set/AllMissingExtra".to_owned(),
                files: all_missing_with_extra,
            },
        ],
        &sidecars,
    );
    let folders: Vec<&str> = found.iter().map(|f| f.folder.as_str()).collect();
    assert_eq!(
        folders,
        vec!["Set/DeletedBonus", "Set/Replaced", "Set/OneMissing"]
    );
    for entry in &found {
        assert_eq!(entry.layouts.len(), 1);
        assert_eq!(entry.layouts[0].disc_id, SPEC_ID);
    }
}

#[test]
fn a_folder_with_no_sidecars_has_no_layout() {
    assert!(one("a", spec_files(), vec![]).is_empty());
}

#[test]
fn lengths_in_order_count_when_the_cddb_id_of_a_sheet_for_other_files_agrees() {
    // The sheet names one image the folder no longer holds; the folder
    // holds the tracks.
    let text = format!(
        "REM DISCID {}\nFILE \"Album.wav\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n",
        spec().cddb()
    );
    let found = one(
        "a",
        spec_files(),
        vec![("a", sidecar(2, "Album.cue", &text))],
    );
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].found, vec![(Method::Cddb, rev_key(2))]);
    assert_eq!(found[0].disc_id, SPEC_ID);
}

#[test]
fn an_accuraterip_id_counts_the_pregap_its_report_prints() {
    // A disc whose first track starts after a 32-frame pregap.
    let shift = 32;
    let bounds: Vec<u64> = SPEC_STARTS
        .iter()
        .copied()
        .chain([SPEC_LEAD_OUT])
        .map(|n| n + shift)
        .collect();
    let first: u64 = bounds.iter().sum();
    let second: u64 = bounds.iter().zip(1..).map(|(n, i)| i * n.max(&1)).sum();
    let report =
        format!("Pregap length 00:00:32\nAccurateRip ID: {first:08x}-{second:08x}-560a5f07\n");
    let found = one(
        "a",
        spec_files(),
        vec![("a", sidecar(5, "a.accurip", &report))],
    );
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].toc.starts[0], 32);
    assert_eq!(found[0].toc.lead_out, SPEC_LEAD_OUT + 32);
}

#[test]
fn a_disc_of_one_track_is_that_track_and_not_an_image() {
    let file = AudioFile {
        item: item_key(7),
        name: "01 Long.flac".to_owned(),
        track: Some(1),
        title: None,
        sectors: Some(1000),
        present: true,
    };
    let log = "Exact Audio Copy\n  1 | 0:00.00 | 0:13.25 | 0 | 999\n";
    let found = one("a", vec![file], vec![("a", sidecar(1, "a.log", log))]);
    assert_eq!(found[0].tracks, [item_key(7)]);
    assert_eq!(found[0].whole_file, None);
}

#[test]
fn a_sheet_is_checked_by_its_own_cddb_id_and_not_another_sheets() {
    let files = spec_files();
    // This sheet fits the files but prints a CDDB ID that disagrees; the
    // other names files the folder does not hold and prints the right one.
    let wrong = format!("REM DISCID 0badf00d\n{}", cue_per_track(&files));
    let other = format!(
        "REM DISCID {}\nFILE \"elsewhere.wav\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n",
        spec().cddb()
    );
    let found = one(
        "a",
        files,
        vec![
            ("a", sidecar(1, "a.cue", &wrong)),
            ("a", sidecar(2, "b.cue", &other)),
        ],
    );
    // The first sheet does not count: its own ID disagrees. The files'
    // lengths in order do, by the ID the other sheet prints.
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].disc_id, SPEC_ID);
    assert_eq!(found[0].found, vec![(Method::Cddb, rev_key(2))]);
    assert!(!found[0].provisional);
}

#[test]
fn numbers_no_cd_can_hold_are_read_as_nothing_and_never_overflow() {
    let huge_log = format!(
        "Exact Audio Copy\n  1 | 0:00.00 | 0:01.00 | 0 | {}\n  1 | 0:00.00 | 0:01.00 | 0 | 18446744073709551615\n",
        u64::from(u32::MAX)
    );
    assert!(
        one(
            "a",
            spec_files(),
            vec![("a", sidecar(1, "a.log", &huge_log))]
        )
        .is_empty()
    );
    let huge_cue = "FILE \"01 Track 1.wav\" WAVE\n  TRACK 01 AUDIO\n    PREGAP 99999999999999:00:00\n    INDEX 01 00:00:00\n";
    // The pregap that cannot be is passed over, and the sheet read without it.
    let found = one(
        "a",
        spec_files(),
        vec![("a", sidecar(1, "a.cue", huge_cue))],
    );
    assert!(found.iter().all(|layout| layout.toc.lead_out <= MAX_SECTOR));
    let huge_report =
        "Pregap length 99999999999999999:00:00\nAccurateRip ID: 00000000-00000000-00000000\n";
    let _ = one(
        "a",
        spec_files(),
        vec![("a", sidecar(1, "a.accurip", huge_report))],
    );
    assert_eq!(sectors(u64::MAX, 44_100, 2, true), None);
    let past = Toc {
        starts: vec![0],
        lead_out: u64::from(u32::MAX),
    };
    assert_eq!(past.disc_id(), None);
}

/// Reference quadratic implementation of `layouts`, kept only to verify the
/// indexed implementation returns identical results on varied fixtures.
fn reference_quadratic_layouts(
    folders: &[Folder],
    sidecars: &BTreeMap<String, Vec<Sidecar>>,
) -> Vec<FolderLayouts> {
    let music: HashSet<&str> = folders.iter().map(|folder| folder.path.as_str()).collect();
    let mut found = Vec::new();
    for folder in folders {
        let mut local: Vec<&Sidecar> = sidecars.get(&folder.path).into_iter().flatten().collect();
        for (sub, items) in sidecars {
            if parent(sub) == Some(folder.path.as_str()) && !music.contains(sub.as_str()) {
                local.extend(items);
            }
        }
        let mut layouts = describe(&folder.files, &local);
        if let Some(above) = parent(&folder.path)
            && !music.contains(above)
            && let Some(items) = sidecars.get(above)
        {
            let items: Vec<&Sidecar> = items.iter().collect();
            let any_present = folder.files.iter().any(|file| file.present);
            let any_exact = layouts.iter().any(Layout::is_exact);
            let covers_folder = |layout: &Layout| {
                let mut files = folder.files.iter();
                (layout.is_exact() || !any_exact && !layout.gapless.is_empty())
                    && files.all(|file| any_present && !file.present || layout.has(file.item))
            };
            for layout in describe(&folder.files, &items) {
                let is_same = |had: &Layout| had.disc_id == layout.disc_id;
                let has_it = layouts.iter().any(|had| is_same(had) && had.places_files());
                if covers_folder(&layout) && !has_it {
                    layouts.retain(|had| !is_same(had));
                    layouts.push(layout);
                }
            }
        }
        if !layouts.is_empty() {
            found.push(FolderLayouts {
                folder: folder.path.clone(),
                layouts,
            });
        }
    }
    found
}

#[test]
fn indexed_layouts_match_reference_on_varied_fixture() {
    let files = spec_files();
    let shifted_files = |offset: i64| -> Vec<AudioFile> {
        files
            .iter()
            .map(|f| AudioFile {
                item: item_key(f.item.raw() + offset),
                ..f.clone()
            })
            .collect()
    };
    let mut folders = vec![
        // Root folder with sidecar in non-music subfolder `Misc`.
        Folder {
            path: String::new(),
            files: shifted_files(0),
        },
        // Album with own CUE and two non-music subfolders (`Logs`, `Support`).
        Folder {
            path: "Artist A/Album 1".to_owned(),
            files: shifted_files(100),
        },
        // Parent and child BOTH hold audio: sidecars must not cross between them.
        Folder {
            path: "Artist B/Parent".to_owned(),
            files: shifted_files(200),
        },
        Folder {
            path: "Artist B/Parent/Bonus".to_owned(),
            files: shifted_files(300),
        },
        // Non-music parent `Set` holding a log above two child folders.
        Folder {
            path: "Set/CD1".to_owned(),
            files: shifted_files(400)
                .into_iter()
                .map(|f| AudioFile {
                    sectors: Some(1),
                    ..f
                })
                .collect(),
        },
        Folder {
            path: "Set/CD2".to_owned(),
            files: shifted_files(500),
        },
        // Folder with whole-disc image and provisional CUE.
        Folder {
            path: "Artist C/Image".to_owned(),
            files: vec![AudioFile {
                item: item_key(900),
                name: "Image.flac".to_owned(),
                track: None,
                title: None,
                sectors: Some(SPEC_LEAD_OUT),
                present: true,
            }],
        },
        // Folder with no nearby sidecars.
        Folder {
            path: "Artist D/Quiet".to_owned(),
            files: shifted_files(600),
        },
    ];
    for idx in 0..40 {
        folders.push(Folder {
            path: format!("Bulk/Folder {idx:03}"),
            files: shifted_files(1000 + idx * 10),
        });
    }

    let mut sidecars: BTreeMap<String, Vec<Sidecar>> = BTreeMap::new();
    sidecars.insert(
        "Misc".to_owned(),
        vec![sidecar(1, "root.log", &eac_table(0))],
    );
    sidecars.insert(
        "Artist A/Album 1".to_owned(),
        vec![sidecar(2, "a.cue", &cue_per_track(&files))],
    );
    sidecars.insert(
        "Artist A/Album 1/Logs".to_owned(),
        vec![sidecar(3, "a.log", &eac_table(0))],
    );
    sidecars.insert(
        "Artist A/Album 1/Support".to_owned(),
        vec![sidecar(4, "b.log", &eac_table(10))],
    );
    sidecars.insert(
        "Artist B/Parent".to_owned(),
        vec![sidecar(5, "parent.log", &eac_table(0))],
    );
    sidecars.insert(
        "Artist B/Parent/Bonus".to_owned(),
        vec![sidecar(6, "bonus.log", &eac_table(20))],
    );
    sidecars.insert("Set".to_owned(), vec![sidecar(7, "set.log", &eac_table(0))]);
    sidecars.insert(
        "Artist C/Image".to_owned(),
        vec![sidecar(8, "img.log", &eac_table(0))],
    );
    // Unrelated sidecars far from audio.
    for idx in 0..40 {
        sidecars.insert(
            format!("Orphan/Dir {idx:03}"),
            vec![sidecar(100 + idx, "orphan.log", &eac_table(0))],
        );
    }

    let expected = reference_quadratic_layouts(&folders, &sidecars);
    let actual = layouts(&folders, &sidecars);
    assert_eq!(actual, expected);
    assert_eq!(actual.len(), 6);
}

#[test]
fn child_sidecar_index_groups_only_non_music_children_in_sorted_order() {
    let mut sidecars: BTreeMap<String, Vec<Sidecar>> = BTreeMap::new();
    sidecars.insert("Album/Logs".to_owned(), vec![sidecar(1, "a.log", "")]);
    sidecars.insert("Album/Misc".to_owned(), vec![sidecar(2, "b.log", "")]);
    sidecars.insert("Album/CD2".to_owned(), vec![sidecar(3, "c.log", "")]);
    sidecars.insert("Top".to_owned(), vec![sidecar(4, "top.log", "")]);
    sidecars.insert(String::new(), vec![sidecar(5, "root.log", "")]);

    let music = HashSet::from(["Album", "Album/CD2"]);
    let index = non_music_child_sidecars(&sidecars, &music);

    assert_eq!(index.len(), 2);
    let album_children: Vec<SidecarRevisionKey> = index["Album"]
        .iter()
        .flat_map(|slice| slice.iter().map(|s| s.revision))
        .collect();
    assert_eq!(album_children, vec![rev_key(1), rev_key(2)]);
    let root_children: Vec<SidecarRevisionKey> = index[""]
        .iter()
        .flat_map(|slice| slice.iter().map(|s| s.revision))
        .collect();
    assert_eq!(root_children, vec![rev_key(4)]);
}

/// The spec's files with this many sectors missing at the end of each.
fn short_by(missing: [u64; 6]) -> Vec<AudioFile> {
    let mut files = spec_files();
    for (file, missing) in files.iter_mut().zip(missing) {
        file.sectors = file.sectors.map(|sectors| sectors - missing);
    }
    files
}

/// What the spec's log, its sectors `shift` later, makes of these files.
fn logged(files: Vec<AudioFile>, shift: u64) -> Layout {
    let log = sidecar(1, "a.log", &eac_table(shift));
    let [found] = <[_; 1]>::try_from(one("a", files, vec![("a", log)])).unwrap();
    found
}

mod gapless {
    use super::*;

    const GAPS: [u64; 6] = [110, 75, 0, 98, 150, 0];

    #[test]
    fn files_without_their_gaps_are_told_apart_from_exact_ones() {
        let found = logged(short_by(GAPS), 0);
        assert_eq!(found.disc_id, SPEC_ID);
        assert_eq!(found.gapless, (101..=106).map(item_key).collect::<Vec<_>>());
        assert_eq!((found.tracks.as_slice(), found.whole_file), (&[][..], None));
        let exact = logged(spec_files(), 0);
        assert_eq!((exact.tracks.len(), exact.gapless.len()), (6, 0));
    }

    #[test]
    fn other_lengths_or_numbers_are_no_disc() {
        type Change = fn(&mut Vec<AudioFile>);
        let of = |change: Change| {
            let mut files = short_by(GAPS);
            change(&mut files);
            logged(files, 0).gapless
        };
        assert_eq!(of(|files| files[0].sectors = Some(15_213 - 600)).len(), 6);
        let changes: [(&str, Change); 6] = [
            ("too short", |files| files[0].sectors = Some(15_213 - 601)),
            ("too long", |files| files[0].sectors = Some(15_214)),
            ("no whole number of sectors", |files| {
                files[0].sectors = None;
            }),
            ("a file too few", |files| drop(files.pop())),
            ("a number twice", |files| files[1].track = Some(1)),
            ("a file too many", |files| {
                let more = AudioFile {
                    item: item_key(199),
                    name: "07 More.flac".to_owned(),
                    track: Some(7),
                    ..files[0].clone()
                };
                files.push(more);
            }),
        ];
        for (what, change) in changes {
            assert_eq!(of(change), [], "{what}");
        }
    }

    #[test]
    fn exact_layout_beside_it_counts_alone() {
        let mut other = eac_table(0);
        // Another disc, of a longer last track.
        other = other.replace("95311", "95400");
        let logs = vec![
            ("a", sidecar(1, "a.log", &eac_table(0))),
            ("a", sidecar(2, "b.log", &other)),
        ];
        let found = one("a", spec_files(), logs);
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|layout| layout.gapless.is_empty()));
    }

    /// The sheet has these files to the sector, but prints another disc's ID.
    #[test]
    fn sheet_of_another_disc_does_not_count_as_exact() {
        let files = short_by(GAPS);
        let sheet =
            cue_per_track(&files).replacen("    INDEX", "    PREGAP 00:04:20\n    INDEX", 1);
        let beside = |sheet: &str| {
            let log = sidecar(1, "a.log", &eac_table(320));
            let sheet = sidecar(2, "a.cue", sheet);
            let found = one("a", files.clone(), vec![("a", log), ("a", sheet)]);
            let [log, cue] = <[_; 2]>::try_from(found).unwrap();
            assert_eq!((cue.toc.starts[0], cue.tracks.len()), (320, 6));
            (cue.provisional, log.gapless.len())
        };
        let other = format!("REM DISCID 12345678\n{sheet}");
        assert_eq!(beside(&other), (true, 6));
        assert_eq!(beside(&sheet), (false, 0));
    }

    #[test]
    fn log_above_the_folder_counts() {
        let above = || ("Set", sidecar(1, "Set.log", &eac_table(0)));
        let found = one("Set/CD1", short_by(GAPS), vec![above()]);
        assert_eq!((found.len(), found[0].gapless.len()), (1, 6));
        // Not beside a sheet that has the files exactly.
        let sheet = sidecar(2, "a.cue", &cue_per_track(&short_by(GAPS)));
        let found = one("Set/CD1", short_by(GAPS), vec![above(), ("Set/CD1", sheet)]);
        assert_eq!((found.len(), found[0].tracks.len()), (1, 6));
    }
}

mod pregap {
    use super::*;

    /// The spec's files with one before them, named and numbered so.
    fn with(name: &str, track: Option<u64>, sectors: u64, files: Vec<AudioFile>) -> Layout {
        logged(after(name, track, sectors, files), 320)
    }

    fn after(
        name: &str,
        track: Option<u64>,
        sectors: u64,
        mut files: Vec<AudioFile>,
    ) -> Vec<AudioFile> {
        let before = AudioFile {
            item: item_key(100),
            name: name.to_owned(),
            track,
            title: None,
            sectors: Some(sectors),
            present: true,
        };
        files.insert(0, before);
        files
    }

    #[test]
    fn log_above_the_folder_covers_it() {
        for files in [spec_files(), short_by([75; 6])] {
            let files = after("00 - Hidden Track.flac", Some(1), 320, files);
            let above = |shift| vec![("Set", sidecar(1, "Set.log", &eac_table(shift)))];
            let found = one("Set/CD1", files.clone(), above(320));
            assert_eq!((found.len(), found[0].pregap), (1, Some(item_key(100))));
            assert_eq!(one("Set/CD1", files, above(321)), []);
        }
    }

    /// The sheet has the gaps that the files lack, so it is of the log's disc
    /// but places none of them.
    #[test]
    fn log_above_counts_beside_a_sheet_that_places_no_file() {
        let songs = short_by([75, 110, 0, 0, 0, 0]);
        let sheet = cue_per_track(&songs)
            .replace("TRACK 02 AUDIO", "TRACK 02 AUDIO\n    PREGAP 00:01:00")
            .replace("TRACK 03 AUDIO", "TRACK 03 AUDIO\n    PREGAP 00:01:35");
        let late = sheet.replace("TRACK 01 AUDIO", "TRACK 01 AUDIO\n    PREGAP 00:04:20");
        let hidden = after("00 - Hidden Track.flac", Some(1), 320, songs.clone());
        for (files, sheet, shift, pregap) in [
            (songs, sheet, 0, None),
            (hidden, late, 320, Some(item_key(100))),
        ] {
            let log = |folder, revision| (folder, sidecar(revision, "a.log", &eac_table(shift)));
            for (printed, provisional) in [("", false), ("REM DISCID 12345678\n", true)] {
                let cue = sidecar(2, "a.cue", &format!("{printed}{sheet}"));
                let cue = ("Set/CD1", cue);
                let [alone] =
                    <[_; 1]>::try_from(one("Set/CD1", files.clone(), vec![cue.clone()])).unwrap();
                assert_eq!(
                    (alone.provisional, alone.places_files()),
                    (provisional, false)
                );

                let both = one("Set/CD1", files.clone(), vec![log("Set", 1), cue]);
                let [found] = <[_; 1]>::try_from(both).unwrap();
                assert_eq!(found.disc_id, alone.disc_id);
                assert_eq!(found.found, [(Method::Log, rev_key(1))]);
                assert_eq!((found.provisional, found.pregap), (false, pregap));
                assert_eq!(found.gapless, (101..=106).map(item_key).collect::<Vec<_>>());
            }
            // One in the folder that places the files stays.
            let logs = vec![log("Set", 1), log("Set/CD1", 3)];
            let [found] = <[_; 1]>::try_from(one("Set/CD1", files, logs)).unwrap();
            assert_eq!(found.found, [(Method::Log, rev_key(3))]);
        }
    }

    #[test]
    fn file_as_long_as_what_is_before_the_first_track_is_found() {
        for (name, track) in [
            ("00 - Hidden Track.flac", Some(1)),
            ("00 - Hidden Track.flac", None),
            ("Hidden Track.flac", Some(0)),
        ] {
            let found = with(name, track, 320, spec_files());
            assert_eq!(found.pregap, Some(item_key(100)), "{name}");
            assert_eq!(found.tracks.len(), 6);
        }
        let short = with("00 - Hidden Track.flac", Some(1), 320, short_by([75; 6]));
        assert_eq!(
            (short.pregap, short.gapless.len()),
            (Some(item_key(100)), 6)
        );
    }

    #[test]
    fn any_other_file_is_none() {
        for (name, track, sectors) in [
            ("00 - Hidden Track.flac", Some(1), 319),
            // As if the lead-in counted.
            ("00 - Hidden Track.flac", Some(1), 320 + 150),
            ("01 - Hidden Track.flac", Some(1), 320),
        ] {
            let found = with(name, track, sectors, spec_files());
            assert_eq!(found.pregap, None, "{name} {sectors}");
        }
        // The disc's own files are not there.
        let missing = spec_files().split_off(1);
        let found = with("00 - Hidden Track.flac", Some(1), 320, missing);
        assert_eq!(found.pregap, None);
        assert_eq!(logged(spec_files(), 0).pregap, None);
    }
}
