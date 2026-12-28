//! Releases of which the library has two copies: two that agree are identified
//! as one, and two that do not are left as they are.

use super::by_hand::{open, refuse, seen};
use super::*;

const RIP: &str = "Moss Arcade/Tin Weather";
const DOWNLOAD: &str = "Moss Arcade/Tin Weather (Download)";
const OTHER: &str = "00000000-0000-4000-8000-0000000000c8";
const SAME_ID: (&str, &str) = (
    "TXXX",
    "MusicBrainz Album Id\x0000000000-0000-4000-8000-0000000000c9",
);

/// What an encoder adds to a track: 40 ms.
const PADDED: [Song; 3] = [("Paper Tides", 78), ("Low Sun", 123), ("Relay", 93)];

/// Writes a copy of the album that names the same release as the others.
fn copy(rig: &mut Rig, folder: &str, songs: &[Song], seed: u32) {
    files(
        rig,
        folder,
        songs,
        seed,
        &[("TALB", "Tin Weather"), SAME_ID],
    );
}

/// The album ripped with a log, and nothing else.
fn rip() -> Rig {
    let mut rig = Rig::new();
    copy(&mut rig, RIP, &FIRST, 10);
    write(
        &mut rig,
        &format!("{RIP}/rip.log"),
        log(&FIRST, 0).as_bytes(),
    );
    rig.scan();
    rig
}

/// The rip beside a copy of these tracks, on the same tracks of the library.
fn with_copy(songs: &[Song], seed: u32) -> Rig {
    let mut rig = rip();
    copy(&mut rig, DOWNLOAD, songs, seed);
    rig.scan();
    assert_eq!(rig.one("SELECT count(*) FROM release"), "1");
    assert_eq!(
        rig.one("SELECT count(DISTINCT track_id) FROM placement"),
        "3"
    );
    assert_eq!(rig.one("SELECT count(*) FROM placement"), "6");
    rig
}

/// Decisions in the libraries of listeners stand by these, those of policies 6 and
/// 7 by the last, which has no discs in it. A change of any withdraws or demotes
/// every match there is.
#[test]
fn hashes_of_single_copies_are_these() {
    let hex = |hash: [u8; 32]| blake3::Hash::from_bytes(hash).to_hex().to_string();
    let hashes = [set(), rip()].map(|rig| {
        let evidence = only(&rig);
        let [now, seven, six] = ["8-a", "7-a", "6-a"].map(|of| evidence.hashes_for(of).unwrap());
        assert_eq!(
            evidence.hashes_for("10-a").unwrap(),
            evidence.hashes().unwrap()
        );
        assert_eq!((seven, seven.identifying), (six, now.identifying));
        [now.identifying, now.describing, seven.describing].map(hex)
    });
    let expected = [
        [
            "216ed28b47ed21333d3428f1249fd4baa96e73dba4ac27e368ad34fd0beab2b5",
            "ff2d25b2d6e1cacc007fe82af66a511f7506b4d1f11837ff90d61d012908d9fc",
            "8deabfbb88e3126d2f863660c75e20f65718d47a45588f387670ea4a70f9ab16",
        ],
        [
            "c172c3560dfd4d71974411d7b3458c60add319904246e1679d00397cad28f747",
            "c677a3bb6b6137208c9fad5b607d7689fe95e960626f711100996a9f6401c475",
            "dfdb88058f6d1c4d0e1eaed52dfb0666ce42182082393fd4f1ce178e1e3e14b9",
        ],
    ];
    assert_eq!(hashes, expected);
}

#[tokio::test]
async fn agreeing_copies_are_identified_as_one() {
    for (songs, seed) in [(FIRST, 10), (PADDED, 40)] {
        let evidence = only(&with_copy(&songs, seed));
        assert_eq!(evidence, only(&rip()));
        let found = found(&evidence, &one()).await;
        assert_eq!(
            attached(found),
            ("disc_id", Some("g".to_owned()), "1".to_owned())
        );
    }
}

/// The copies have the same audio, so they are on the same tracks.
#[tokio::test]
async fn copies_that_conflict_attach_nothing() {
    let mut other = FIRST;
    other[1].0 = "Quarry Road";
    let evidence = only(&with_copy(&other, 10));
    assert_eq!(evidence.album.files.len(), 6);
    for fake in [one(), close(&[pressing("1", "g", 1987, &[&FIRST])])] {
        let found = found(&evidence, &fake).await;
        assert_eq!(
            found.decision,
            Decision::Nothing(Misfit::TrackCount),
            "{found:?}"
        );
    }
}

#[test]
fn log_of_each_copy_is_of_the_one_disc() {
    let mut rig = with_copy(&FIRST, 40);
    let mut put = |start| {
        let path = format!("{DOWNLOAD}/rip.log");
        write(&mut rig, &path, log(&FIRST, start).as_bytes());
        rig.scan();
        only(&rig).discs
    };
    assert_eq!(put(0), [disc(&FIRST, 0)]);
    let both = Disc {
        files: vec![0, 1, 2],
        tocs: vec![toc(&FIRST, 0), toc(&FIRST, 30)],
        logged: true,
        barcodes: Default::default(),
        gapless: false,
    };
    assert_eq!(put(30), [both]);
}

/// The library keeps both files on the track they shared, and shows one number
/// for it. The disc is that of the tag, or of the album's title.
#[test]
fn retagged_copy_is_none() {
    const ALBUM: &str = "Tin Weather";
    for moved in [
        (ALBUM, "2", "1"),
        (ALBUM, "1", "2"),
        ("Tin Weather (Disc 2)", "1", "1"),
    ] {
        let mut rig = Rig::new();
        let mut put = |folder: &str, (album, disc, track)| {
            let named = [("TIT2", "Low Sun"), ("TALB", album), SAME_ID];
            let tags = [&named[..], &[("TPOS", disc), ("TRCK", track)]].concat();
            write(&mut rig, &format!("{folder}/a.aiff"), &aiff(75, 1, &tags));
            rig.scan();
            let tracks = "SELECT count(DISTINCT track_id) FROM placement";
            assert_eq!(rig.one(tracks), "1");
            only(&rig).album.files.len()
        };
        assert_eq!(put(RIP, (ALBUM, "1", "1")), 1);
        assert_eq!(put(DOWNLOAD, (ALBUM, "1", "1")), 1);
        assert_eq!(put(DOWNLOAD, moved), 2, "{moved:?}");
        // The other follows, so they are copies again.
        assert_eq!(put(RIP, moved), 1, "{moved:?}");
    }
}

/// The files share a track from when neither named a disc, and stay on it.
#[test]
fn copy_that_names_no_disc_is_on_the_first() {
    let mut rig = Rig::new();
    let mut put = |folder: &str, disc: &[(&str, &str)]| {
        let named = [("TIT2", "Low Sun"), ("TALB", "Tin Weather"), ("TRCK", "1")];
        let tags = [&named[..], &[SAME_ID], disc].concat();
        write(&mut rig, &format!("{folder}/a.aiff"), &aiff(75, 1, &tags));
        rig.scan();
        let tracks = "SELECT count(DISTINCT track_id) FROM placement";
        assert_eq!(rig.one(tracks), "1");
        only(&rig).album.files.len()
    };
    assert_eq!(put(RIP, &[]), 1);
    assert_eq!(put(DOWNLOAD, &[]), 1);
    assert_eq!(put(DOWNLOAD, &[("TPOS", "1/1")]), 1);
    assert_eq!(put(DOWNLOAD, &[("TPOS", "2")]), 2);
}

/// Each disc has a first track, and two copies of it.
#[tokio::test]
async fn copies_of_a_set_are_told_apart_by_disc() {
    let mut rig = Rig::new();
    for folder in [RIP, DOWNLOAD] {
        for (disc, songs, seed) in [("1", FIRST, 10), ("2", SECOND, 20)] {
            let folder = format!("{folder}/CD{disc}");
            let tags = [("TALB", "Tin Weather"), ("TPOS", disc), SAME_ID];
            files(&mut rig, &folder, &songs, seed, &tags);
            let path = format!("{folder}/rip.log");
            write(&mut rig, &path, log(&songs, 0).as_bytes());
        }
    }
    rig.scan();
    assert_eq!(rig.one("SELECT count(*) FROM placement"), "12");
    let evidence = only(&rig);
    assert_eq!(evidence.album, only(&set()).album);
    assert_eq!(evidence.discs, [disc(&FIRST, 0), disc(&SECOND, 3)]);
    let both = pressing("1", "g", 1987, &[&FIRST, &SECOND]);
    let mut on_second = both.clone();
    for medium in &mut on_second.media {
        medium.is_disc = !medium.is_disc;
    }
    let mut fake = known(&[both]);
    fake.discs.insert(disc_id(&SECOND), vec![on_second]);
    assert_eq!(attached(found(&evidence, &fake).await).2, "1");
}

/// A track has a file while any copy of it is there.
#[test]
fn missing_copy_leaves_the_track_to_the_other() {
    let mut rig = with_copy(&FIRST, 40);
    std::fs::remove_file(rig.root().join(RIP).join("01 Paper Tides.aiff")).unwrap();
    rig.scan();
    let evidence = only(&rig);
    assert_eq!(evidence.album, only(&rip()).album);
    // The log is beside a rip that is no longer whole.
    assert_eq!(evidence.discs, []);
    std::fs::remove_file(rig.root().join(DOWNLOAD).join("01 Paper Tides.aiff")).unwrap();
    rig.scan();
    assert_eq!(super::evidence(&rig), BTreeMap::new());
}

/// Without a number, two tracks that sound alike are told from two copies of
/// one by nothing.
#[test]
fn files_without_numbers_are_no_copies() {
    let mut rig = Rig::new();
    for name in ["a", "b"] {
        let bytes = aiff(75, 1, &[("TIT2", "Rest"), ("TALB", "Tin Weather")]);
        write(&mut rig, &format!("{RIP}/{name}.aiff"), &bytes);
    }
    rig.scan();
    assert_eq!(
        rig.one("SELECT count(DISTINCT track_id) FROM placement"),
        "1"
    );
    assert_eq!(only(&rig).album.files.len(), 2);
}

/// Each copy may be tagged with another release, and both are looked up.
#[test]
fn identifiers_of_every_copy_are_kept() {
    let mut rig = with_copy(&FIRST, 10);
    let kept = only(&rig).identifiers;
    assert!(kept.iter().all(|of| of.len() == 1), "{kept:?}");
    let sql = "UPDATE track SET release_id = (SELECT min(id) FROM release)";
    let tags = [
        ("TALB", "Tin Weather"),
        (
            "TXXX",
            "MusicBrainz Album Id\x0000000000-0000-4000-8000-0000000000c8",
        ),
    ];
    files(&mut rig, DOWNLOAD, &FIRST, 10, &tags);
    rig.scan();
    crate::invent::testing::tamper(&rig.library, sql);
    let releases = rig.library.read(Releases::read).unwrap();
    let mut all = releases.ids().map(|id| releases.evidence(id).unwrap());
    let named: std::collections::BTreeSet<_> = all
        .next()
        .unwrap()
        .identifiers
        .into_iter()
        .flatten()
        .collect();
    let named: Vec<_> = named.into_iter().map(|of| of.value).collect();
    assert_eq!(named, [OTHER, TAG]);
}

/// A failure from before copies were taken together is made again by itself.
#[tokio::test]
async fn copies_that_were_counted_twice_are_looked_up_again() {
    let rig = with_copy(&FIRST, 10);
    let mut twice = only(&rig);
    let files = twice.album.files.iter();
    twice.album.files = files.flat_map(|of| [of.clone(), of.clone()]).collect();
    assert_eq!(twice.album.files.len(), 6);
    let before = decided(&twice, &one()).await;
    assert_eq!(before.outcome, DecisionOutcome::Nothing);
    store(&rig, before);
    assert_eq!(fate(&rig, ""), WITHDRAWN);
}

/// A copy that agrees says nothing new, so the match stands as it comes and
/// goes. What a listener is shown has every file all the same.
#[tokio::test]
async fn match_stands_when_a_copy_is_added() {
    let mut rig = rip();
    let release = open(&rig)["Tin Weather"];
    store(&rig, decided(&only(&rig), &one()).await);
    let alone = seen(&rig.library, release);
    copy(&mut rig, DOWNLOAD, &FIRST, 40);
    rig.scan();
    assert_eq!(fate(&rig, ""), SETTLED);
    let shown = seen(&rig.library, release);
    assert_ne!(shown, alone);
    std::fs::remove_file(rig.root().join(DOWNLOAD).join("03 Relay.aiff")).unwrap();
    rig.scan();
    assert_eq!(fate(&rig, ""), SETTLED);
    assert_ne!(seen(&rig.library, release), shown);
}

#[test]
fn refusal_is_of_the_files_of_every_copy() {
    let rig = with_copy(&FIRST, 10);
    let release = open(&rig)["Tin Weather"];
    super::by_hand::choose(&rig.library, 1, release, "1").unwrap();
    let items = "SELECT json_array_length(record, '$.items') FROM curation_decision
                 ORDER BY id DESC LIMIT 1";
    assert_eq!(rig.one(items), "6");
    refuse(&rig.library, 2, release, "1").unwrap();
    assert_eq!(rig.one(items), "6");
    assert!(!only(&rig).refused.is_empty());
}
