//! Releases whose files are not laid out as their disc is: without the gaps
//! between its tracks, with a file before its first, or with a tag missing.

use super::*;
use crate::proposal_tests::id3;
use crate::testing::cd_wav;

/// The disc that the log has, with gaps of 75 and 110 sectors before its second
/// and third tracks.
const LOGGED: [Song; 3] = [("Paper Tides", 1_075), ("Low Sun", 1_210), ("Relay", 900)];
/// The same without them.
const GAPLESS: [Song; 3] = [("Paper Tides", 1_000), ("Low Sun", 1_100), ("Relay", 900)];

/// These files of the album beside the log of that disc.
fn beside_the_log(songs: &[Song]) -> Evidence {
    let mut rig = Rig::new();
    files(&mut rig, FOLDER, songs, 10, &[("TALB", "Tin Weather")]);
    let text = log(&LOGGED, 0);
    write(&mut rig, &format!("{FOLDER}/rip.log"), text.as_bytes());
    rig.scan();
    only(&rig)
}

fn knows(by_id: bool) -> Fake {
    let of = |release| BTreeMap::from([(disc_id(&LOGGED), vec![release])]);
    let release = pressing("1", "g", 1987, &[&LOGGED]);
    if by_id {
        Fake {
            discs: of(release),
            ..Fake::default()
        }
    } else {
        Fake {
            close: of(release),
            ..Fake::default()
        }
    }
}

/// Every step may attach here, and the same files with their gaps are attached.
#[tokio::test]
async fn disc_without_its_gaps_is_only_suggested() {
    let gapless = beside_the_log(&GAPLESS);
    let mut expected = disc(&LOGGED, 0);
    expected.gapless = true;
    assert_eq!(gapless.discs, [expected]);
    let exact = beside_the_log(&LOGGED);
    assert_eq!(exact.discs, [disc(&LOGGED, 0)]);
    for (fake, step) in [(knows(true), "disc_id"), (knows(false), "toc")] {
        let policy = attaching("");
        let asked = decided_by(&policy, &gapless, &fake).await;
        assert_eq!(asked.outcome, DecisionOutcome::Suggested, "{step}");
        assert_eq!(asked.step.as_deref(), Some(step));
        assert_eq!(asked.reason.as_deref(), Some("incomplete_answer"));
        let attached = decided_by(&policy, &exact, &fake).await;
        assert_eq!(attached.outcome, DecisionOutcome::Attached, "{step}");
    }
}

#[test]
fn only_a_disc_without_its_gaps_is_written_as_one() {
    let json = |songs| serde_json::to_string(&beside_the_log(songs).discs).unwrap();
    assert!(json(&GAPLESS).contains("\"gapless\":true"));
    assert!(!json(&LOGGED).contains("gapless"));
}

#[test]
fn other_lengths_or_too_few_files_give_no_disc() {
    let longer = [GAPLESS[0], GAPLESS[1], ("Relay", 901)];
    let shorter = [GAPLESS[0], ("Low Sun", 609), GAPLESS[2]];
    for songs in [&longer[..], &shorter, &GAPLESS[..2]] {
        assert_eq!(beside_the_log(songs).discs, [], "{songs:?}");
    }
}

/// The album with the 320 sectors before its first track in a file of their own,
/// with these tags besides its title, and with `disc` as the others' disc.
fn with_hidden(tags: &[(&str, &str)], disc: &[(&str, &str)]) -> Rig {
    let mut rig = Rig::new();
    let on = [&[("TALB", "Tin Weather"), ("TPE2", "Moss Arcade")], disc].concat();
    files(&mut rig, FOLDER, &FIRST, 10, &on);
    let hidden = [("TIT2", "Tin Overture"), ("TALB", "Tin Weather")];
    let hidden = [&hidden, tags].concat();
    let path = format!("{FOLDER}/00 - Tin Overture.aiff");
    write(&mut rig, &path, &aiff(320, 40, &hidden));
    let text = log(&FIRST, 320);
    write(&mut rig, &format!("{FOLDER}/rip.log"), text.as_bytes());
    rig.scan();
    rig
}

#[tokio::test]
async fn hidden_track_tagged_as_the_first_is_told_by_its_length() {
    let by = ("TPE1", "Moss Arcade");
    let known = ("TPE2", "Moss Arcade");
    let unknown = ("TPE2", "Unknown Artist");
    let first = ("TRCK", "1");
    for (tags, disc) in [
        (&[by, known, first][..], &[][..]),
        (&[by, unknown, first], &[]),
        (&[by, unknown, ("TRCK", "0")], &[]),
        // The others say which disc they are on, and it does not.
        (&[by, known, first], &[("TPOS", "1")]),
        (&[by, unknown, ("TRCK", "0")], &[("TPOS", "1")]),
    ] {
        let evidence = only(&with_hidden(tags, disc));
        let files = evidence.album.files.iter();
        let files: Vec<_> = files.map(|of| (&*of.title, of.hidden, of.number)).collect();
        assert_eq!(
            files,
            [
                ("Tin Overture", true, Some(0)),
                ("Paper Tides", false, Some(1)),
                ("Low Sun", false, Some(2)),
                ("Relay", false, Some(3)),
            ],
            "{tags:?} {disc:?}"
        );
        assert_eq!(evidence.discs[0].files, [1, 2, 3]);
        let fake = Fake {
            discs: BTreeMap::from([(
                toc(&FIRST, 320).disc_id().unwrap(),
                vec![pressing("1", "g", 1987, &[&FIRST])],
            )]),
            ..Fake::default()
        };
        assert_eq!(attached(found(&evidence, &fake).await).0, "disc_id");
    }
}

/// Without a log that says so, two files are both the first track.
#[test]
fn hidden_track_tagged_as_the_first_is_none_of_another_length() {
    let mut rig = with_hidden(&[("TPE2", "Moss Arcade"), ("TRCK", "1")], &[]);
    let text = log(&FIRST, 321);
    write(&mut rig, &format!("{FOLDER}/rip.log"), text.as_bytes());
    rig.scan();
    assert!(only(&rig).album.files.iter().all(|of| !of.hidden));
}

#[test]
fn compilation_that_lacks_one_album_artist_keeps_its_disc() {
    let mut rig = Rig::new();
    let artists = ["Ada Wren", "Ninefold", "Fern Depot"];
    for ((number, (title, sectors)), artist) in (1..).zip(FIRST).zip(artists) {
        let track = number.to_string();
        let mut tags = vec![("TIT2", title), ("TPE1", artist), ("TRCK", &track)];
        tags.extend([("TALB", "Tin Weather"), ("TCMP", "1")]);
        if number > 1 {
            tags.push(("TPE2", "Various"));
        }
        let path = format!("{FOLDER}/{number:0>2} {title}.aiff");
        write(&mut rig, &path, &aiff(sectors, number, &tags));
    }
    let text = log(&FIRST, 0);
    write(&mut rig, &format!("{FOLDER}/rip.log"), text.as_bytes());
    rig.scan();
    assert_eq!(only(&rig).discs, [disc(&FIRST, 0)]);
}

/// Taggers write the ID3 chunk of a WAV file after its audio.
#[test]
fn wav_files_tagged_after_their_audio_are_an_album() {
    let mut rig = Rig::new();
    for (number, (title, sectors)) in (1..).zip(FIRST) {
        let track = number.to_string();
        let tag = id3(&[
            ("TIT2", title),
            ("TPE1", "Moss Arcade"),
            ("TALB", "Tin Weather"),
            ("TRCK", &track),
        ]);
        let mut bytes = cd_wav(sectors, number);
        bytes.extend(if number == 1 { b"id3 " } else { b"ID3 " });
        bytes.extend((tag.len() as u32).to_le_bytes());
        bytes.extend(tag);
        let size = (bytes.len() as u32 - 8).to_le_bytes();
        bytes[4..8].copy_from_slice(&size);
        write(&mut rig, &format!("{FOLDER}/{number}.wav"), &bytes);
    }
    rig.scan();
    let album = only(&rig).album;
    assert_eq!(album.names, ["Tin Weather"]);
    let files = album.files.iter();
    let files: Vec<_> = files
        .map(|of| (&*of.title, &*of.artist, of.number))
        .collect();
    let by = |title, number| (title, "Moss Arcade", Some(number));
    assert_eq!(
        files,
        [by("Paper Tides", 1), by("Low Sun", 2), by("Relay", 3)]
    );
}
