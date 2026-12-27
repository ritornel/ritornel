use std::fs;

use ritornel_device::*;

use super::catalog::{self, Track, set, tracks, usage};

fn music(tracks: &[Track]) -> Result<Vec<u8>> {
    catalog::music(tracks, super::driver::library_id(Token([2; 16])))
}
use super::driver::{DB, Ipod};

fn track(id: u32, dbid: u64) -> Track {
    let p = ObjectPath::new(format!("iPod_Control/Music/F00/{id:04X}.mp3")).unwrap();
    let meta = TrackMetadata {
        title: Some("mhit, 雪, 🎵".into()),
        duration_ms: Some(120_000),
        carry: Some(CarryUsage {
            play_count: 7,
            rating: 60,
        }),
        ..Default::default()
    };
    Track::mp3(id, dbid, p, &meta, 1_000_000, 44100).unwrap()
}

fn rows(stride: usize, count: usize) -> Vec<u8> {
    let mut data = catalog::record(b"mhdp", 96, &[(8, stride as u32), (12, count as u32)]);
    data.resize(96 + stride * count, 0);
    data
}

#[test]
fn every_truncation_fails() {
    let db = music(&[track(3, 104)]).unwrap();
    assert_eq!(music(&tracks(&db).unwrap()).unwrap(), db);
    for n in 0..db.len() {
        assert!(tracks(&db[..n]).is_err());
    }
    let counts = rows(28, 1);
    for n in 0..counts.len() {
        assert!(usage(&[track(3, 104)], Some(&counts[..n])).is_err());
    }
}

#[test]
fn malformed_nested_lengths_and_ambiguous_ids_fail() {
    let db = music(&[track(1, 9)]).unwrap();
    for at in [
        244 + 8,
        244 + 96 + 4,
        244 + 96 + 92 + 8,
        244 + 96 + 92 + 328 + 8,
    ] {
        for value in [0, 11, u32::MAX] {
            let mut bad = db.clone();
            set(&mut bad, at, value);
            assert!(tracks(&bad).is_err());
        }
    }
    for duplicate in [track(2, 9), track(1, 10)] {
        assert!(tracks(&music(&[track(1, 9), duplicate]).unwrap()).is_err());
    }
}

#[test]
fn counts_follow_physical_order_and_repeat_reads_are_identical() {
    let db = music(&[track(11, 91), track(2, 38)]).unwrap();
    let tracks = tracks(&db).unwrap();
    for stride in [12, 16, 20, 28] {
        let mut data = rows(stride, 2);
        set(&mut data, 96 + stride, 3);
        if stride >= 16 {
            set(&mut data, 96 + stride + 12, 80);
        }
        let read = usage(&tracks, Some(&data)).unwrap();
        assert_eq!(read, usage(&tracks, Some(&data)).unwrap());
        assert_eq!(read[0].key, ObjectKey::Persistent(91));
        assert_eq!(read[0].play_count, 7);
        assert_eq!(read[0].rating, if stride == 12 { 60 } else { 0 });
        assert_eq!(read[1].key, ObjectKey::Persistent(38));
        assert_eq!(read[1].play_count, 10);
        assert_eq!(read[1].rating, if stride == 12 { 60 } else { 80 });
    }
}

#[test]
fn invalid_counts_are_never_treated_as_zero() {
    let tracks = [track(1, 9)];
    for mut data in [
        rows(28, 2),
        rows(28, 0),
        rows(0, 1),
        rows(27, 1),
        rows(32, 1),
    ] {
        assert!(usage(&tracks, Some(&data)).is_err());
        data.push(1);
        assert!(usage(&tracks, Some(&data)).is_err());
    }
    for (offset, value) in [
        (0, 0),
        (4, 0),
        (8, u32::MAX),
        (12, u32::MAX),
        (96, u32::MAX),
        (108, 101),
    ] {
        let mut data = rows(28, 1);
        set(&mut data, offset, value);
        assert!(usage(&tracks, Some(&data)).is_err());
    }
}

fn disk() -> (tempfile::TempDir, Volume, Ipod) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_owned();
    fs::create_dir_all(root.join("iPod_Control/Device")).unwrap();
    fs::write(
        root.join("iPod_Control/Device/SysInfo"),
        "ModelNumStr: MA444\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("iPod_Control/iTunes")).unwrap();

    let vol = Volume {
        root: root.clone(),
        identity: Default::default(),
        filesystem: None,
        removable: true,
        usb: None,
    };
    (
        dir,
        vol,
        Ipod(None, super::model::identify("MA444").unwrap()),
    )
}

#[test]
fn rockbox_and_other_generations_are_left_alone() {
    let (_dir, v, driver) = disk();
    assert!(driver.recognises(&v));
    for name in [
        "iPod_Control/iTunes/iTunesCDB",
        "iPod_Control/iTunes/iTunesSD",
        ".rockbox/rockbox-info.txt",
    ] {
        let at = v.root.join(name);
        fs::create_dir_all(at.parent().unwrap()).unwrap();
        fs::write(&at, b"").unwrap();
        assert!(!driver.recognises(&v));
        assert!(driver.open(&v).is_err());
        fs::remove_file(at).unwrap();
    }
    fs::write(
        v.root.join("iPod_Control/Device/SysInfo"),
        "ModelNumStr: MC293\n",
    )
    .unwrap();
    assert!(!driver.recognises(&v));
    assert!(!v.root.join(".ritornel").exists());
}

fn inventory(s: &mut dyn DeviceSession) -> Result<InventoryPage> {
    s.inventory(
        &InventoryScope {
            inventory: Token([1; 16]),
            music_root: None,
        },
        None,
        &|| false,
    )
}

#[test]
fn changing_a_catalog_after_inventory_invalidates_counts() {
    let (_dir, v, driver) = disk();
    let mut session = driver.open(&v).unwrap();
    inventory(&mut *session).unwrap();
    let mut foreign = music(&[]).unwrap();
    set(&mut foreign, 16, 0x75);
    fs::write(v.root.join(DB), &foreign).unwrap();
    assert!(session.play_counters().unwrap().read_usage().is_err());
    assert!(inventory(&mut *session).is_err());
    assert_eq!(fs::read(v.root.join(DB)).unwrap(), foreign);
}

#[test]
fn unlisted_audio_is_preserved() {
    let (_dir, v, driver) = disk();
    let file = v.root.join("iPod_Control/Music/F01/0001.mp3");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, b"existing").unwrap();
    assert!(inventory(&mut *driver.open(&v).unwrap()).is_err());
    assert_eq!(fs::read(file).unwrap(), b"existing");
}

#[test]
fn same_length_reorder_refuses_positional_counts() {
    let (_dir, v, driver) = disk();
    let mut songs = Vec::new();
    for id in [1, 2] {
        let (dbid, name) = super::driver::identity(Token([1; 16]), id);
        let p = ObjectPath::new(name.clone()).unwrap();
        fs::create_dir_all(v.root.join(&name).parent().unwrap()).unwrap();
        fs::write(v.root.join(&name), b"mp3").unwrap();
        let meta = TrackMetadata {
            duration_ms: Some(123),
            ..Default::default()
        };
        songs.push(Track::mp3(id, dbid, p, &meta, 3, 44100).unwrap());
    }
    let mut blank = driver.open(&v).unwrap();
    inventory(&mut *blank).unwrap_err();
    fs::create_dir_all(v.root.join(".ritornel")).unwrap();
    fs::write(
        v.root.join(".ritornel/root.json"),
        RootMarker {
            target: Token([3; 16]),
            root: Token([2; 16]),
            epoch: 1,
            run: None,
        }
        .to_text(),
    )
    .unwrap();
    fs::write(v.root.join(DB), music(&songs).unwrap()).unwrap();
    let mut counts = rows(28, 2);
    set(&mut counts, 96, 2);
    let file = v.root.join("iPod_Control/iTunes/Play Counts");
    fs::write(&file, &counts).unwrap();
    let mut session = driver.open(&v).unwrap();
    inventory(&mut *session).unwrap();
    let read = session.play_counters().unwrap().read_usage().unwrap();
    assert_eq!(read[0].key, songs[0].key());
    assert_eq!(read[0].play_count, 2);
    songs.reverse();
    fs::write(v.root.join(DB), music(&songs).unwrap()).unwrap();
    assert!(inventory(&mut *driver.open(&v).unwrap()).is_err());
    assert_eq!(fs::read(file).unwrap(), counts);
}

struct Transfer;
impl Progress for Transfer {
    fn written(&self, _: u64) {}
    fn cancelled(&self) -> bool {
        false
    }
}

fn authorise(session: &mut dyn DeviceSession) -> Authority {
    let auth = Authority {
        inventory: Token([1; 16]),
        root: Token([2; 16]),
        epoch: 1,
        reserve_bytes: 0,
    };
    let marker = RootMarker {
        target: Token([3; 16]),
        root: auth.root,
        epoch: 1,
        run: None,
    };
    session
        .write_marker(&auth, Marker::Root, &marker.to_text())
        .unwrap();
    auth
}

#[test]
fn unsupported_audio_leaves_the_next_add_usable() {
    let (_dir, v, driver) = disk();
    let mut session = driver.open(&v).unwrap();
    inventory(&mut *session).unwrap();
    let auth = authorise(&mut *session);
    let meta = TrackMetadata {
        duration_ms: Some(3000),
        ..Default::default()
    };
    let mut send = |mut audio: &[u8]| {
        session.put(
            &auth,
            Put {
                path: &ObjectPath::new("test.mp3").unwrap(),
                expected: super::driver::expected(audio),
                replaces: None,
                reader: &mut audio,
                metadata: Some(&meta),
            },
            &Transfer,
        )
    };
    // The MPEG version 01 is reserved.
    assert!(matches!(
        send(&[0xff, 0xeb, 0x80, 0]),
        Err(DeviceError::Unsupported)
    ));
    assert!(!v.root.join("iPod_Control/Music").exists());
    assert!(!v.root.join(DB).exists());

    // Cross the prefix boundary to exercise replay into the verified copy.
    let mut audio = vec![0; 70_000];
    audio[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0]);
    let added = send(&audio).unwrap();
    assert_eq!(fs::read(v.root.join(added.path)).unwrap(), audio);
    assert_eq!(
        inventory(&mut *driver.open(&v).unwrap())
            .unwrap()
            .objects
            .len(),
        1
    );
}

#[test]
fn stop_after_publication_keeps_the_track_in_the_catalog() {
    struct StopAtPublish(std::path::PathBuf);
    impl Progress for StopAtPublish {
        fn written(&self, _: u64) {}
        fn cancelled(&self) -> bool {
            self.0.is_file()
        }
    }

    let (_dir, v, driver) = disk();
    let mut session = driver.open(&v).unwrap();
    inventory(&mut *session).unwrap();
    let auth = authorise(&mut *session);
    let stop = StopAtPublish(v.root.join(super::driver::identity(Token([1; 16]), 1).1));
    let audio = [0xff, 0xfb, 0x90, 0];
    let put = Put {
        path: &ObjectPath::new("test.mp3").unwrap(),
        expected: super::driver::expected(&audio),
        replaces: None,
        reader: &mut &audio[..],
        metadata: Some(&TrackMetadata {
            duration_ms: Some(3000),
            ..Default::default()
        }),
    };
    let added = session.put(&auth, put, &stop).unwrap();
    assert!(stop.cancelled());
    let next = inventory(&mut *driver.open(&v).unwrap()).unwrap();
    assert_eq!(next.objects, [added]);
}

#[test]
fn pending_plays_and_otg_block_before_copy() {
    for name in [
        "Play Counts",
        "OTGPlaylistInfo",
        "OTGPlaylistInfo_1",
        "PlayCounts.plist",
    ] {
        let (_dir, v, driver) = disk();
        let mut session = driver.open(&v).unwrap();
        inventory(&mut *session).unwrap();
        let auth = authorise(&mut *session);
        let file = v.root.join("iPod_Control/iTunes").join(name);
        fs::write(&file, b"pending").unwrap();
        let put = Put {
            path: &ObjectPath::new("test.mp3").unwrap(),
            expected: super::driver::expected(b"mp3"),
            replaces: None,
            reader: &mut &b"mp3"[..],
            metadata: Some(&TrackMetadata::default()),
        };
        assert!(matches!(
            session.put(&auth, put, &Transfer),
            Err(DeviceError::Busy)
        ));
        assert!(!v.root.join("iPod_Control/Music").exists());
        assert_eq!(fs::read(file).unwrap(), b"pending");
        assert!(!v.root.join(DB).exists());
    }
}

#[test]
fn malformed_image_count_cannot_overflow_the_next_image_id() {
    let frames = [(1017, 56), (1016, 140)];
    let mut db = super::art::update(frames, None, 50, 255, [0, 0]).unwrap();
    set(&mut db, 132 + 96 + 8, u32::MAX);
    assert!(super::art::update(frames, Some(&db), 51, 80, [0, 0]).is_err());
}

#[test]
fn changing_a_rule_retags_replaces_and_removes_only_verified_music() {
    let (_dir, v, driver) = disk();
    let mut session = driver.open(&v).unwrap();
    inventory(&mut *session).unwrap();
    let auth = authorise(&mut *session);
    let path = ObjectPath::new("test.mp3").unwrap();
    let mut metadata = TrackMetadata {
        duration_ms: Some(1000),
        title: Some("Sun".to_owned()),
        ..Default::default()
    };
    let a = [0xff, 0xfb, 0x90, 0];
    let before = super::driver::expected(&a);
    let first = session
        .put(
            &auth,
            Put {
                path: &path,
                expected: before,
                replaces: None,
                metadata: Some(&metadata),
                reader: &mut &a[..],
            },
            &Transfer,
        )
        .unwrap();
    metadata.title = Some("Morning".to_owned());
    metadata.duration_ms = None;
    session
        .object_db()
        .unwrap()
        .retag(&auth, &first.key, before.signature, &metadata)
        .unwrap();
    let catalog = fs::read(v.root.join(DB)).unwrap();
    assert!(catalog.windows(14).any(|w| w == catalog::utf16("Morning")));
    assert_eq!(fs::read(v.root.join(&first.path)).unwrap(), a);
    assert_eq!(tracks(&catalog).unwrap()[0].key(), first.key);
    let b = [0xff, 0xf3, 0x80, 0];
    let after = super::driver::expected(&b);
    metadata.duration_ms = Some(2000);
    let replacement = session
        .put(
            &auth,
            Put {
                path: &path,
                expected: after,
                replaces: Some(Replaces {
                    key: &first.key,
                    signature: before.signature,
                    delete_first: true,
                }),
                metadata: Some(&metadata),
                reader: &mut &b[..],
            },
            &Transfer,
        )
        .unwrap();
    assert_ne!(first.key, replacement.key);
    assert!(!v.root.join(first.path).exists());
    let catalog = fs::read(v.root.join(DB)).unwrap();
    assert_eq!(
        catalog::read32(&tracks(&catalog).unwrap()[0].raw, 60).unwrap() >> 16,
        22050
    );
    assert!(matches!(
        session.delete(&auth, &replacement.key, before.signature),
        Err(DeviceError::Conflict(_))
    ));
    assert_eq!(fs::read(v.root.join(DB)).unwrap(), catalog);
    assert_eq!(fs::read(v.root.join(&replacement.path)).unwrap(), b);
    session
        .delete(&auth, &replacement.key, after.signature)
        .unwrap();
    assert!(!v.root.join(replacement.path).exists());
    assert!(
        inventory(&mut *driver.open(&v).unwrap())
            .unwrap()
            .objects
            .is_empty()
    );
}

fn put_tone(
    session: &mut dyn DeviceSession,
    auth: &Authority,
    progress: &dyn Progress,
) -> Result<Object> {
    let audio = [0, 0, 0xff, 0xfb, 0x90, 0];
    session.put(
        auth,
        Put {
            path: &ObjectPath::new("tone.mp3").unwrap(),
            expected: super::driver::expected(&audio),
            replaces: None,
            reader: &mut &audio[..],
            metadata: Some(&TrackMetadata {
                duration_ms: Some(5000),
                ..Default::default()
            }),
        },
        progress,
    )
}

#[test]
fn first_copy_cut_before_catalog_commit_can_restart() {
    struct Interrupt(std::path::PathBuf);
    impl Progress for Interrupt {
        fn cancelled(&self) -> bool {
            false
        }
        fn written(&self, _: u64) {
            // Make the next catalog change fail after the audio was staged.
            fs::write(&self.0, b"pending playlist").unwrap();
        }
    }

    let (_dir, v, driver) = disk();
    let mut session = driver.open(&v).unwrap();
    inventory(&mut *session).unwrap();
    let auth = authorise(&mut *session);
    let sidecar = v.root.join("iPod_Control/iTunes/OTGPlaylistInfo");
    assert!(matches!(
        put_tone(&mut *session, &auth, &Interrupt(sidecar.clone())),
        Err(DeviceError::Busy)
    ));
    let orphan = v.root.join(super::driver::identity(auth.inventory, 1).1);
    let bytes = fs::read(&orphan).unwrap();
    assert_eq!(fs::read(v.root.join(DB)).unwrap(), music(&[]).unwrap());
    assert_eq!(fs::read(&sidecar).unwrap(), b"pending playlist");
    drop(session);
    // Simulate the player retiring the evidence before the next sync.
    fs::remove_file(sidecar).unwrap();
    let mut reopened = driver.open(&v).unwrap();
    let retry = Authority {
        inventory: Token([9; 16]),
        ..auth
    };
    let page = reopened
        .inventory(
            &InventoryScope {
                inventory: retry.inventory,
                music_root: None,
            },
            None,
            &|| false,
        )
        .unwrap();
    assert!(page.objects.is_empty());
    let added = put_tone(&mut *reopened, &retry, &Transfer).unwrap();
    assert_eq!(fs::read(orphan).unwrap(), bytes);
    assert_eq!(inventory(&mut *reopened).unwrap().objects, [added]);
}

#[test]
fn inventory_keeps_actual_spelling_for_catalog_paths() {
    let (_dir, v, driver) = disk();
    let mut session = driver.open(&v).unwrap();
    inventory(&mut *session).unwrap();
    let auth = authorise(&mut *session);
    let added = put_tone(&mut *session, &auth, &Transfer).unwrap();
    let expected = session.whole(&added.key).unwrap();
    drop(session);
    let control = v.root.join("iPod_Control");
    fs::rename(control.join("Music"), control.join("temp")).unwrap();
    fs::rename(control.join("temp"), control.join("MUSIC")).unwrap();
    let mut reopened = driver.open(&v).unwrap();
    let page = inventory(&mut *reopened).unwrap();
    assert_eq!(page.objects[0].key, added.key);
    assert_eq!(reopened.whole(&added.key).unwrap(), expected);
    reopened
        .delete(&auth, &added.key, expected.signature)
        .unwrap();
    assert!(inventory(&mut *reopened).unwrap().objects.is_empty());
}

#[test]
fn an_unmarked_catalog_must_still_match_the_entire_layout() {
    let (_dir, v, driver) = disk();
    let mut foreign = music(&[]).unwrap();
    let title = catalog::utf16("Ritornel");
    let at = foreign
        .windows(title.len())
        .position(|w| w == title)
        .unwrap();
    foreign[at] = b'X';
    fs::write(v.root.join(DB), &foreign).unwrap();
    let mut session = driver.open(&v).unwrap();
    assert!(inventory(&mut *session).is_err());
    assert_eq!(fs::read(v.root.join(DB)).unwrap(), foreign);
    assert!(!v.root.join(".ritornel").exists());
}

#[test]
fn empty_music_directories_may_have_appledouble_metadata() {
    let (_dir, v, driver) = disk();
    let music = v.root.join("iPod_Control/MUSIC");
    fs::create_dir_all(music.join("F01")).unwrap();
    let sidecar = music.join("._F01");
    fs::write(&sidecar, b"unrelated").unwrap();
    assert!(matches!(
        inventory(&mut *driver.open(&v).unwrap()),
        Err(DeviceError::Conflict(_))
    ));
    let header = [0, 5, 22, 7, 0, 2, 0, 0];
    fs::write(&sidecar, header).unwrap();
    let mut session = driver.open(&v).unwrap();
    assert!(inventory(&mut *session).unwrap().objects.is_empty());
    let auth = authorise(&mut *session);
    put_tone(&mut *session, &auth, &Transfer).unwrap();
    assert_eq!(fs::read(sidecar).unwrap(), header);
    assert_eq!(
        inventory(&mut *driver.open(&v).unwrap())
            .unwrap()
            .objects
            .len(),
        1
    );
}
