use std::cell::Cell;
use std::fs;

use super::*;
use crate::platform::link;
use crate::{Replaces, Token, VolumeIdentity};

/// A family that knows nothing but a log.
struct Plain;

impl Family for Plain {
    fn probe(&self, _: &Files) -> Result<Probe> {
        Ok(Probe::default())
    }
    fn logs(&self, _: &Files) -> Result<Vec<(String, String)>> {
        Ok(vec![(
            "plays.log".to_owned(),
            ".player/plays.log".to_owned(),
        )])
    }
}

const ROOT: Token = Token([7; 16]);
const INVENTORY: Token = Token([8; 16]);

const ALLOWED: Authority = Authority {
    inventory: INVENTORY,
    root: ROOT,
    epoch: 1,
    reserve_bytes: 0,
};

struct Going;
impl Progress for Going {
    fn cancelled(&self) -> bool {
        false
    }
    fn written(&self, _: u64) {}
}

fn scratch() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("ritornel-device-mounted-")
        .tempdir()
        .unwrap()
}

fn volume(root: &Path) -> Volume {
    Volume {
        root: root.to_owned(),
        identity: VolumeIdentity::default(),
        filesystem: None,
        removable: true,
        usb: None,
    }
}

fn session(root: &Path) -> MountedSession<Plain> {
    MountedSession::open(&volume(root), Plain, None).unwrap()
}

fn marker() -> RootMarker {
    RootMarker {
        target: Token([1; 16]),
        root: ROOT,
        epoch: 1,
        run: None,
    }
}

/// Every object, in pages, under the music root.
fn inventory(session: &mut MountedSession<Plain>, token: Token) -> Vec<Object> {
    let scope = InventoryScope {
        inventory: token,
        music_root: ObjectPath::new("Music"),
    };
    let (mut found, mut cursor) = (Vec::new(), None);
    loop {
        let page = session.inventory(&scope, cursor, &|| false).unwrap();
        found.extend(page.objects);
        match page.next {
            Some(next) => cursor = Some(next),
            None => return found,
        }
    }
}

#[test]
fn stopping_a_mounted_inventory_interrupts_its_first_page() {
    let dir = scratch();
    fs::create_dir(dir.path().join("Music")).unwrap();
    for n in 0..10 {
        fs::write(dir.path().join(format!("Music/{n}.flac")), b"audio").unwrap();
    }
    let mut session = session(dir.path());
    let scope = InventoryScope {
        inventory: INVENTORY,
        music_root: ObjectPath::new("Music"),
    };
    let calls = Cell::new(0);
    let stopped = || {
        calls.set(calls.get() + 1);
        calls.get() >= 4
    };
    assert!(matches!(
        session.inventory(&scope, None, &stopped),
        Err(DeviceError::Cancelled)
    ));
    assert!(matches!(
        session.inventory(&scope, Some(0), &|| false),
        Err(DeviceError::NotAuthorized)
    ));
    assert_eq!(inventory(&mut session, INVENTORY).len(), 10);
}

/// A session that has read and adopted `root`.
fn adopted(root: &Path) -> MountedSession<Plain> {
    let mut session = session(root);
    inventory(&mut session, INVENTORY);
    session
        .write_marker(&ALLOWED, Marker::Root, &marker().to_text())
        .unwrap();
    session
}

fn expected(bytes: &[u8]) -> Expected {
    let digest = Digest(*blake3::hash(bytes).as_bytes());
    let sampled = if bytes.len() as u64 <= 2 * SAMPLE_BYTES {
        digest
    } else {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&bytes[..SAMPLE_BYTES as usize]);
        hasher.update(&bytes[bytes.len() - SAMPLE_BYTES as usize..]);
        Digest(*hasher.finalize().as_bytes())
    };
    Expected {
        signature: Signature {
            bytes: bytes.len() as u64,
            sampled,
        },
        digest,
    }
}

fn put(
    session: &mut MountedSession<Plain>,
    path: &str,
    bytes: &[u8],
    replaces: Option<Replaces<'_>>,
) -> Result<Object> {
    session.put(
        &ALLOWED,
        Put {
            path: &at(path),
            expected: expected(bytes),
            replaces,
            metadata: None,
            reader: &mut &bytes[..],
        },
        &Going,
    )
}

fn at(path: &str) -> ObjectPath {
    ObjectPath::new(path).unwrap()
}

fn keyed(path: &str) -> ObjectKey {
    ObjectKey::Path(at(path))
}

fn parts_left(root: &Path) -> usize {
    fs::read_dir(root.join(".ritornel/tmp")).map_or(0, Iterator::count)
}

#[test]
fn a_file_is_written_whole_seen_again_and_deleted_as_it_was() {
    let dir = scratch();
    let mut session = adopted(dir.path());
    let path = "Music/Moss Arcade/Paper Kites/01 Drift.mp3";
    // Longer than both its ends, so that what is sampled is not all of it.
    let bytes: Vec<u8> = (0..3 * SAMPLE_BYTES as u32).map(|n| n as u8).collect();
    let object = put(&mut session, path, &bytes, None).unwrap();
    assert_eq!((object.path.as_str(), object.bytes), (path, 3 << 20));
    assert_eq!(fs::read(dir.path().join(path)).unwrap(), bytes);
    assert_eq!(parts_left(dir.path()), 0);
    let key = keyed(path);
    let signature = session.signature(&key).unwrap();
    assert_eq!(signature, expected(&bytes).signature);
    assert_eq!(session.read_range(&key, 2, 3).unwrap(), [2, 3, 4]);
    assert_eq!(
        inventory(&mut session, INVENTORY)
            .into_iter()
            .map(|object| object.path)
            .collect::<Vec<_>>(),
        [path]
    );
    session.delete(&ALLOWED, &key, signature).unwrap();
    assert_eq!(session.stat(&[key]).unwrap(), [None]);
    // The folders it left empty go, and the music root stays.
    assert!(!dir.path().join("Music/Moss Arcade").exists());
    assert!(dir.path().join("Music").exists());
}

#[test]
fn a_write_stands_on_this_sessions_inventory_and_the_markers_root_and_epoch() {
    let dir = scratch();
    let refused = |done: Result<Object>| matches!(done, Err(DeviceError::NotAuthorized));
    let mut session = session(dir.path());
    let text = marker().to_text();
    // No inventory yet, not even for the marker.
    assert!(session.write_marker(&ALLOWED, Marker::Root, &text).is_err());
    inventory(&mut session, INVENTORY);
    // Not adopted yet.
    assert!(refused(put(&mut session, "Music/a.mp3", b"a", None)));
    // A marker says what its authority is for.
    let other = RootMarker {
        epoch: 2,
        ..marker()
    };
    assert!(
        session
            .write_marker(&ALLOWED, Marker::Root, &other.to_text())
            .is_err()
    );
    session.write_marker(&ALLOWED, Marker::Root, &text).unwrap();
    put(&mut session, "Music/a.mp3", b"a", None).unwrap();
    for authority in [
        Authority {
            inventory: Token([9; 16]),
            ..ALLOWED
        },
        Authority {
            root: Token([9; 16]),
            ..ALLOWED
        },
        Authority {
            epoch: 2,
            ..ALLOWED
        },
    ] {
        let done = session.put(
            &authority,
            Put {
                path: &at("Music/b.mp3"),
                expected: expected(b"b"),
                replaces: None,
                metadata: None,
                reader: &mut &b"b"[..],
            },
            &Going,
        );
        assert!(refused(done), "{authority:?}");
    }
    // One begun and not finished authorises nothing.
    for at in 0..PAGE {
        fs::write(dir.path().join(format!("Music/{at}.mp3")), b"x").unwrap();
    }
    let page = session
        .inventory(
            &InventoryScope {
                inventory: INVENTORY,
                music_root: ObjectPath::new("Music"),
            },
            None,
            &|| false,
        )
        .unwrap();
    assert_eq!((page.objects.len(), page.next), (PAGE, Some(PAGE as u64)));
    assert!(refused(put(&mut session, "Music/b.mp3", b"b", None)));
    // Another session's does not carry over.
    let mut again = super::tests::session(dir.path());
    assert!(refused(put(&mut again, "Music/b.mp3", b"b", None)));
}

#[test]
fn nothing_is_written_outside_the_music_root_or_through_a_link() {
    let dir = scratch();
    let elsewhere = scratch();
    fs::write(elsewhere.path().join("kept.mp3"), b"kept").unwrap();
    let mut session = adopted(dir.path());
    for path in [
        "a.mp3",
        "Musical/a.mp3",
        ".ritornel/a.mp3",
        "Music",
        // What some host reads as another place, or another file.
        "Music/C:a.mp3",
        "Music/a.mp3:stream",
        "Music/a.mp3.",
        "Music/.. /a.mp3",
        "Music/NUL.mp3",
    ] {
        assert!(put(&mut session, path, b"a", None).is_err(), "{path}");
        assert!(session.read_range(&keyed(path), 0, 1).is_err(), "{path}");
    }
    assert!(!dir.path().join("Music").exists());
    fs::create_dir(dir.path().join("Music")).unwrap();
    link(elsewhere.path(), &dir.path().join("Music/linked"));
    link(
        &elsewhere.path().join("kept.mp3"),
        &dir.path().join("Music/kept.mp3"),
    );
    assert!(put(&mut session, "Music/linked/a.mp3", b"a", None).is_err());
    let file = put(&mut session, "Music/kept.mp3", b"a", None);
    assert!(matches!(file, Err(DeviceError::Conflict(_))), "{file:?}");
    // Nor is one followed to be read, hashed or deleted.
    let through = keyed("Music/kept.mp3");
    assert!(session.read_range(&through, 0, 4).is_err());
    assert!(session.signature(&through).is_err());
    let under = keyed("Music/linked/kept.mp3");
    assert!(session.read_range(&under, 0, 4).is_err());
    for key in [&through, &under] {
        assert!(
            session
                .delete(&ALLOWED, key, expected(b"kept").signature)
                .is_err()
        );
    }
    assert_eq!(
        fs::read(elsewhere.path().join("kept.mp3")).unwrap(),
        b"kept"
    );
    assert!(!elsewhere.path().join("a.mp3").exists());
    // A link is listed as something in the way, and what is behind it is not.
    let seen: Vec<_> = inventory(&mut session, INVENTORY)
        .into_iter()
        .map(|object| (object.path, object.bytes))
        .collect();
    assert_eq!(
        seen,
        [
            ("Music/kept.mp3".to_owned(), 0),
            ("Music/linked".to_owned(), 0)
        ]
    );
    // Ritornel's own folder may not be one either.
    let other = scratch();
    link(elsewhere.path(), &other.path().join(".ritornel"));
    let mut session = super::tests::session(other.path());
    inventory(&mut session, INVENTORY);
    assert!(
        session
            .write_marker(&ALLOWED, Marker::Root, &marker().to_text())
            .is_err()
    );
    assert!(!elsewhere.path().join("root.json").exists());
}

#[test]
fn an_add_never_overwrites_and_a_replace_destroys_only_what_it_was_shown() {
    let dir = scratch();
    let mut session = adopted(dir.path());
    let at = |path: &str| dir.path().join(path);
    put(&mut session, "Music/a.mp3", b"old", None).unwrap();
    let Err(DeviceError::Conflict(Some(found))) = put(&mut session, "Music/a.mp3", b"new", None)
    else {
        panic!("an add over a file is refused");
    };
    assert_eq!(found, expected(b"old").signature);
    let key = keyed("Music/a.mp3");
    let shown = |bytes: &[u8], delete_first| Replaces {
        key: &key,
        signature: expected(bytes).signature,
        delete_first,
    };
    for delete_first in [false, true] {
        let done = put(
            &mut session,
            "Music/a.mp3",
            b"new",
            Some(shown(b"odd", delete_first)),
        );
        assert!(matches!(done, Err(DeviceError::Conflict(Some(_)))));
        assert_eq!(fs::read(at("Music/a.mp3")).unwrap(), b"old");
    }
    put(
        &mut session,
        "Music/a.mp3",
        b"newer",
        Some(shown(b"old", false)),
    )
    .unwrap();
    assert_eq!(fs::read(at("Music/a.mp3")).unwrap(), b"newer");
    put(
        &mut session,
        "Music/a.mp3",
        b"newest",
        Some(shown(b"newer", true)),
    )
    .unwrap();
    assert_eq!(fs::read(at("Music/a.mp3")).unwrap(), b"newest");
    // One of another format has another name, and the old one goes.
    put(
        &mut session,
        "Music/a.flac",
        b"flac",
        Some(shown(b"newest", false)),
    )
    .unwrap();
    assert!(!at("Music/a.mp3").exists());
    assert_eq!(fs::read(at("Music/a.flac")).unwrap(), b"flac");
    // A delete of what is not there, or not the same, is a conflict too.
    for (path, bytes) in [("Music/a.mp3", b"newest"), ("Music/a.flac", b"other!")] {
        let done = session.delete(&ALLOWED, &keyed(path), expected(bytes).signature);
        assert!(matches!(done, Err(DeviceError::Conflict(_))), "{path}");
    }
    assert!(at("Music/a.flac").exists());
}

#[test]
fn what_arrives_wrong_or_is_given_up_publishes_nothing() {
    struct Stops(Cell<u32>);
    impl Progress for Stops {
        fn cancelled(&self) -> bool {
            self.0.get() > 0
        }
        fn written(&self, _: u64) {
            self.0.set(self.0.get() + 1);
        }
    }
    struct Breaks;
    impl Read for Breaks {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::NotFound.into())
        }
    }
    let dir = scratch();
    let mut session = adopted(dir.path());
    let big = vec![5; 3 * BLOCK];
    let go = |session: &mut MountedSession<Plain>,
              expected: Expected,
              reader: &mut dyn Read,
              progress: &dyn Progress| {
        session.put(
            &ALLOWED,
            Put {
                path: &at("Music/a.mp3"),
                expected,
                replaces: None,
                metadata: None,
                reader,
            },
            progress,
        )
    };
    let good = expected(&big);
    for wrong in [&big[1..], &[&big[..], &[0]].concat(), &vec![6; 3 * BLOCK]] {
        let done = go(&mut session, good, &mut &wrong[..], &Going);
        assert!(matches!(done, Err(DeviceError::DigestMismatch)));
    }
    let done = go(&mut session, good, &mut &big[..], &Stops(Cell::new(0)));
    assert!(matches!(done, Err(DeviceError::Cancelled)));
    let done = go(&mut session, good, &mut Breaks, &Going);
    assert!(matches!(done, Err(DeviceError::Io(_))), "{done:?}");
    assert!(!dir.path().join("Music/a.mp3").exists());
    assert_eq!(parts_left(dir.path()), 0);
}

#[test]
fn a_put_that_would_eat_the_reserve_is_refused_and_a_crash_leaves_only_parts() {
    let dir = scratch();
    let mut session = adopted(dir.path());
    let free = session.storage().unwrap().free_bytes;
    let mut bytes = &b"a"[..];
    let done = session.put(
        &Authority {
            reserve_bytes: free.saturating_mul(2),
            ..ALLOWED
        },
        Put {
            path: &at("Music/a.mp3"),
            expected: expected(b"a"),
            replaces: None,
            metadata: None,
            reader: &mut bytes,
        },
        &Going,
    );
    assert!(matches!(done, Err(DeviceError::NoSpace)));
    fs::write(dir.path().join(".ritornel/tmp/9.part"), b"half").unwrap();
    fs::write(dir.path().join(".ritornel/tmp/note.txt"), b"theirs").unwrap();
    session.clear_partial(&ALLOWED).unwrap();
    assert_eq!(parts_left(dir.path()), 1);
}

#[test]
fn a_file_in_the_place_of_a_folder_is_nothing_under_it_and_does_not_stop_a_look() {
    let dir = scratch();
    let mut session = adopted(dir.path());
    put(&mut session, "Music/b.mp3", b"b", None).unwrap();
    fs::write(dir.path().join("Music/Artist"), b"theirs").unwrap();
    let keys = [keyed("Music/Artist/Album/old.mp3"), keyed("Music/b.mp3")];
    let found = session.stat(&keys).unwrap();
    assert_eq!(found[0], None);
    assert_eq!(found[1].as_ref().map(|one| one.bytes), Some(1));
    for done in [
        session.signature(&keys[0]).map(drop),
        session.whole(&keys[0]).map(drop),
    ] {
        assert!(matches!(done, Err(DeviceError::NotFound)), "{done:?}");
    }
    // Nothing is written over it.
    assert!(put(&mut session, "Music/Artist/new.mp3", b"n", None).is_err());
    let signature = expected(b"old").signature;
    assert!(matches!(
        session.delete(&ALLOWED, &keys[0], signature),
        Err(DeviceError::Conflict(None))
    ));
    assert_eq!(
        fs::read(dir.path().join("Music/Artist")).unwrap(),
        b"theirs"
    );
}

#[test]
fn a_file_or_a_link_where_the_music_root_would_be_is_what_an_inventory_finds() {
    let elsewhere = scratch();
    fs::write(elsewhere.path().join("theirs.mp3"), b"theirs").unwrap();
    for (root, in_the_way) in [("Music", "Music"), ("A/Music", "A/Music"), ("A/Music", "A")] {
        for linked in [false, true] {
            let dir = scratch();
            let path = dir.path().join(in_the_way);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            if linked {
                link(elsewhere.path(), &path);
            } else {
                fs::write(&path, b"theirs").unwrap();
            }
            let mut session = session(dir.path());
            let scope = InventoryScope {
                inventory: INVENTORY,
                music_root: ObjectPath::new(root),
            };
            let page = session.inventory(&scope, None, &|| false).unwrap();
            assert_eq!(page.next, None);
            let found: Vec<_> = page
                .objects
                .iter()
                .map(|one| (one.path.as_str(), one.bytes))
                .collect();
            assert_eq!(found, [(in_the_way, if linked { 0 } else { 6 })]);
            // The inventory is complete, and what is in the way stays so.
            session
                .write_marker(&ALLOWED, Marker::Root, &marker().to_text())
                .unwrap();
            let new = format!("{root}/Artist/a.mp3");
            assert_eq!(session.stat(&[keyed(&new)]).unwrap(), [None]);
            assert!(put(&mut session, &new, b"a", None).is_err());
            if !linked {
                assert_eq!(fs::read(&path).unwrap(), b"theirs");
            }
            assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 1);
        }
    }
}

#[test]
fn a_marker_is_removed_with_its_folder_only_by_its_own_root_and_epoch() {
    let dir = scratch();
    let mut session = adopted(dir.path());
    put(&mut session, "Music/a.mp3", b"a", None).unwrap();
    fs::write(dir.path().join(".ritornel/tmp/9.part"), b"half").unwrap();
    for authority in [
        Authority {
            inventory: Token([9; 16]),
            ..ALLOWED
        },
        Authority {
            root: Token([9; 16]),
            ..ALLOWED
        },
        Authority {
            epoch: 2,
            ..ALLOWED
        },
    ] {
        let done = session.remove_marker(&authority, Marker::Root);
        assert!(matches!(done, Err(DeviceError::NotAuthorized)));
        assert!(session.read_marker(Marker::Root).unwrap().is_some());
    }
    session.remove_marker(&ALLOWED, Marker::Root).unwrap();
    assert_eq!(session.read_marker(Marker::Root).unwrap(), None);
    assert!(!dir.path().join(".ritornel").exists());
    // The files stay, and one that is not there is removed already.
    assert!(dir.path().join("Music/a.mp3").exists());
    session.remove_marker(&ALLOWED, Marker::Root).unwrap();
    // What is not Ritornel's keeps the folder, and a marker that cannot be
    // read is no one's to remove.
    let mut session = adopted(dir.path());
    fs::write(dir.path().join(".ritornel/note.txt"), b"theirs").unwrap();
    session.remove_marker(&ALLOWED, Marker::Root).unwrap();
    assert!(dir.path().join(".ritornel/note.txt").exists());
    fs::write(dir.path().join(".ritornel/root.json"), b"odd").unwrap();
    assert!(session.remove_marker(&ALLOWED, Marker::Root).is_err());
    assert!(dir.path().join(".ritornel/root.json").exists());
    // Nor is a link followed to one.
    let elsewhere = scratch();
    fs::write(elsewhere.path().join("root.json"), marker().to_text()).unwrap();
    let other = scratch();
    link(elsewhere.path(), &other.path().join(".ritornel"));
    let mut session = super::tests::session(other.path());
    inventory(&mut session, INVENTORY);
    assert!(session.remove_marker(&ALLOWED, Marker::Root).is_err());
    assert!(elsewhere.path().join("root.json").exists());
}

#[test]
fn a_sidecar_goes_only_beside_a_file_written_since_the_inventory_with_its_own_header() {
    const HEADER: &[u8] = &[0, 5, 0x16, 7, 0, 2, 0, 0];
    let dir = scratch();
    let music = dir.path().join("Music");
    fs::create_dir(&music).unwrap();
    // There before anything was written.
    fs::write(music.join("._old.mp3"), HEADER).unwrap();
    let mut session = adopted(dir.path());
    let keys: Vec<ObjectKey> = ["new.mp3", "old.mp3", "odd.mp3", "bare.mp3", "gone.mp3"]
        .iter()
        .map(|name| keyed(&format!("Music/{name}")))
        .collect();
    for path in [
        "Music/new.mp3",
        "Music/old.mp3",
        "Music/odd.mp3",
        "Music/bare.mp3",
    ] {
        put(&mut session, path, b"a", None).unwrap();
    }
    fs::write(music.join("._new.mp3"), HEADER).unwrap();
    fs::write(music.join("._odd.mp3"), b"not one of the system's").unwrap();
    // Beside nothing Ritornel wrote.
    fs::write(music.join("._gone.mp3"), HEADER).unwrap();
    fs::write(music.join("._theirs.mp3"), HEADER).unwrap();
    let found = session.clear_sidecars(&ALLOWED, &keys).unwrap();
    // The old one, the odd one and the one whose file is gone stay. One
    // beside a file never asked about is not looked at.
    assert_eq!(
        found,
        Sidecars {
            removed: 1,
            left: 3
        }
    );
    assert!(!music.join("._new.mp3").exists());
    for name in ["._old.mp3", "._odd.mp3", "._gone.mp3", "._theirs.mp3"] {
        assert!(music.join(name).exists(), "{name}");
    }
}

#[test]
fn a_sidecar_the_inventory_saw_in_another_case_or_composition_stays_and_is_counted_once() {
    const HEADER: &[u8] = &[0, 5, 0x16, 7];
    let dir = scratch();
    let music = dir.path().join("Music");
    fs::create_dir(&music).unwrap();
    // As a volume that ignores case, or gives names decomposed, lists them.
    fs::write(music.join("._SONG.MP3"), HEADER).unwrap();
    fs::write(music.join("._Cafe\u{301}.mp3"), HEADER).unwrap();
    // Two small letters with one capital.
    fs::write(music.join("._\u{3c2}.mp3"), HEADER).unwrap();
    let mut session = adopted(dir.path());
    for (path, sidecar) in [
        ("Music/song.mp3", "._song.mp3"),
        ("Music/Caf\u{e9}.mp3", "._Caf\u{e9}.mp3"),
        ("Music/\u{3c3}.mp3", "._\u{3c3}.mp3"),
    ] {
        put(&mut session, path, b"a", None).unwrap();
        // Where names are told apart by case, the one beside it too.
        fs::write(music.join(sidecar), HEADER).unwrap();
    }
    put(&mut session, "Music/new.mp3", b"a", None).unwrap();
    fs::write(music.join("._new.mp3"), b"not one of the system's").unwrap();
    let keys = [
        keyed("Music/song.mp3"),
        keyed("Music/Caf\u{e9}.mp3"),
        keyed("Music/\u{3c3}.mp3"),
        keyed("Music/new.mp3"),
        keyed("Music/new.mp3"),
    ];
    let found = session.clear_sidecars(&ALLOWED, &keys).unwrap();
    assert_eq!(
        found,
        Sidecars {
            removed: 0,
            left: 4
        }
    );
    assert!(music.join("._\u{3c2}.mp3").exists());
    assert!(music.join("._\u{3c3}.mp3").exists());
    assert!(music.join("._song.mp3").exists());
    assert!(music.join("._Caf\u{e9}.mp3").exists());
}

#[test]
fn a_sidecar_beside_a_folder_a_file_was_written_in_goes_up_to_the_music_root() {
    let dir = scratch();
    let music = dir.path().join("Music");
    let mut session = adopted(dir.path());
    let written = [
        "Music/Moss Arcade/Paper Kites/01 Drift.mp3",
        "Music/Moss Arcade/Paper Kites/02 Lull.mp3",
        "Music/Moss Arcade/Tin Roof/01 Rain.mp3",
    ];
    for path in written {
        put(&mut session, path, b"a", None).unwrap();
    }
    let made = [
        "._Moss Arcade",
        "Moss Arcade/._Paper Kites",
        "Moss Arcade/._Tin Roof",
        "Moss Arcade/Paper Kites/._01 Drift.mp3",
    ];
    // Beside the music root, and beside a folder nothing was written in.
    fs::create_dir(music.join("Theirs")).unwrap();
    let theirs = [dir.path().join("._Music"), music.join("._Theirs")];
    for sidecar in made
        .iter()
        .map(|path| music.join(path))
        .chain(theirs.clone())
    {
        fs::write(sidecar, APPLE_DOUBLE).unwrap();
    }
    let keys = written.map(keyed);
    let found = session.clear_sidecars(&ALLOWED, &keys).unwrap();
    assert_eq!(
        found,
        Sidecars {
            removed: 4,
            left: 0
        }
    );
    for sidecar in made {
        assert!(!music.join(sidecar).exists(), "{sidecar}");
    }
    for sidecar in theirs {
        assert!(sidecar.exists(), "{}", sidecar.display());
    }
    for path in written {
        assert!(dir.path().join(path).exists(), "{path}");
    }
    // There is nothing left to find.
    let again = session.clear_sidecars(&ALLOWED, &keys).unwrap();
    assert_eq!(again, Sidecars::default());
}

#[test]
fn a_folders_sidecar_stays_where_it_was_seen_is_not_the_systems_or_its_folder_is_gone() {
    let dir = scratch();
    let music = dir.path().join("Music");
    fs::create_dir(&music).unwrap();
    // As a volume that ignores case lists it.
    fs::write(music.join("._OLD"), APPLE_DOUBLE).unwrap();
    let mut session = adopted(dir.path());
    let written = [
        "Music/Old/01.mp3",
        "Music/Odd/01.mp3",
        "Music/Short/01.mp3",
        "Music/Linked/01.mp3",
        "Music/Gone/01.mp3",
    ];
    for path in written {
        put(&mut session, path, b"a", None).unwrap();
    }
    // Where names are told apart by case, the one beside it too.
    fs::write(music.join("._Old"), APPLE_DOUBLE).unwrap();
    fs::write(music.join("._Odd"), b"not one of the system's").unwrap();
    fs::write(music.join("._Short"), &APPLE_DOUBLE[..3]).unwrap();
    let elsewhere = scratch();
    let target = elsewhere.path().join("double");
    fs::write(&target, APPLE_DOUBLE).unwrap();
    link(&target, &music.join("._Linked"));
    fs::remove_dir_all(music.join("Gone")).unwrap();
    fs::write(music.join("._Gone"), APPLE_DOUBLE).unwrap();
    let found = session
        .clear_sidecars(&ALLOWED, &written.map(keyed))
        .unwrap();
    assert_eq!(
        found,
        Sidecars {
            removed: 0,
            left: 5
        }
    );
    for sidecar in ["._OLD", "._Old", "._Odd", "._Short", "._Linked", "._Gone"] {
        assert!(music.join(sidecar).symlink_metadata().is_ok(), "{sidecar}");
    }
    assert!(target.exists());
    // One the inventory saw is counted once.
    let found = session.clear_sidecars(&ALLOWED, &[keyed("Music/Old/01.mp3")]);
    assert_eq!(
        found.unwrap(),
        Sidecars {
            removed: 0,
            left: 1
        }
    );
    // A file where the folder was is not what it is of.
    fs::write(music.join("Gone"), b"a file").unwrap();
    assert!(
        session
            .clear_sidecars(&ALLOWED, &[keyed("Music/Gone/01.mp3")])
            .is_err()
    );
    assert!(music.join("._Gone").exists());
}

#[test]
fn without_a_music_root_a_sidecar_goes_beside_every_folder_above_a_file_written() {
    let dir = scratch();
    let mut session = session(dir.path());
    let scope = InventoryScope {
        inventory: INVENTORY,
        music_root: None,
    };
    session.inventory(&scope, None, &|| false).unwrap();
    session
        .write_marker(&ALLOWED, Marker::Root, &marker().to_text())
        .unwrap();
    put(&mut session, "Moss Arcade/Paper Kites/01.mp3", b"a", None).unwrap();
    for sidecar in ["._Moss Arcade", "Moss Arcade/._Paper Kites", "._.ritornel"] {
        fs::write(dir.path().join(sidecar), APPLE_DOUBLE).unwrap();
    }
    let keys = [keyed("Moss Arcade/Paper Kites/01.mp3")];
    let found = session.clear_sidecars(&ALLOWED, &keys).unwrap();
    assert_eq!(
        found,
        Sidecars {
            removed: 2,
            left: 0
        }
    );
    // Beside Ritornel's own folder, which is no folder a file is written in.
    assert!(dir.path().join("._.ritornel").exists());
    let own = [keyed(".ritornel/tmp/1.part")];
    assert!(matches!(
        session.clear_sidecars(&ALLOWED, &own),
        Err(DeviceError::NotAuthorized)
    ));
}

#[test]
fn a_marker_is_removed_with_the_sidecars_of_what_ritornel_keeps_and_no_others() {
    let dir = scratch();
    let own = dir.path().join(".ritornel");
    let mut session = adopted(dir.path());
    let made = ["._root.json", "._tmp", "tmp/1.part", "tmp/._1.part"];
    for name in made {
        fs::write(own.join(name), APPLE_DOUBLE).unwrap();
    }
    // Not for another root, and none is touched then.
    let other = Authority {
        root: Token([9; 16]),
        ..ALLOWED
    };
    assert!(session.remove_marker(&other, Marker::Root).is_err());
    for name in made {
        assert!(own.join(name).exists(), "{name}");
    }
    session.remove_marker(&ALLOWED, Marker::Root).unwrap();
    assert!(!own.exists());
    // One that is not the system's by its header, or is beside nothing of
    // Ritornel's, keeps the folder.
    let mut session = adopted(dir.path());
    fs::write(own.join("._root.json"), b"theirs").unwrap();
    fs::write(own.join("._note.txt"), APPLE_DOUBLE).unwrap();
    session.remove_marker(&ALLOWED, Marker::Root).unwrap();
    assert!(!own.join("root.json").exists());
    assert!(own.join("._root.json").exists());
    assert!(own.join("._note.txt").exists());
}

#[test]
fn a_folder_that_holds_only_a_sidecar_is_not_tidied_away() {
    let dir = scratch();
    let artist = dir.path().join("Music/Moss Arcade");
    let album = artist.join("Paper Kites");
    fs::create_dir_all(&album).unwrap();
    fs::write(album.join("01.mp3"), b"a").unwrap();
    fs::write(album.join("._theirs"), b"theirs").unwrap();
    let mut session = adopted(dir.path());
    let key = keyed("Music/Moss Arcade/Paper Kites/01.mp3");
    let signature = session.signature(&key).unwrap();
    session.delete(&ALLOWED, &key, signature).unwrap();
    assert_eq!(fs::read(album.join("._theirs")).unwrap(), b"theirs");
    // Nor is one beside a folder that goes, of another name.
    fs::remove_file(album.join("._theirs")).unwrap();
    fs::write(artist.join("._theirs"), APPLE_DOUBLE).unwrap();
    put(
        &mut session,
        "Music/Moss Arcade/Paper Kites/01.mp3",
        b"a",
        None,
    )
    .unwrap();
    session.delete(&ALLOWED, &key, signature).unwrap();
    assert!(!album.exists());
    assert!(artist.join("._theirs").exists());
}

#[test]
fn a_sidecar_beside_a_folder_the_inventory_saw_stays() {
    let dir = scratch();
    let music = dir.path().join("Music");
    fs::create_dir_all(music.join("Moss Arcade/Album")).unwrap();
    let mut session = adopted(dir.path());
    let written = [
        "Music/Moss Arcade/Album/01.mp3",
        "Music/Moss Arcade/Single/01.mp3",
    ];
    for path in written {
        put(&mut session, path, b"a", None).unwrap();
    }
    // As when someone tags the folders after the inventory.
    let theirs = ["._Moss Arcade", "Moss Arcade/._Album"];
    let made = ["Moss Arcade/._Single", "Moss Arcade/Album/._01.mp3"];
    for sidecar in theirs.iter().chain(&made) {
        fs::write(music.join(sidecar), APPLE_DOUBLE).unwrap();
    }
    let found = session
        .clear_sidecars(&ALLOWED, &written.map(keyed))
        .unwrap();
    assert_eq!(
        found,
        Sidecars {
            removed: 2,
            left: 0
        }
    );
    for sidecar in theirs {
        assert!(music.join(sidecar).exists(), "{sidecar}");
    }
    for sidecar in made {
        assert!(!music.join(sidecar).exists(), "{sidecar}");
    }
}

#[test]
fn folders_told_apart_by_case_are_each_looked_beside() {
    let dir = scratch();
    fs::create_dir(dir.path().join("a")).unwrap();
    if dir.path().join("A").exists() {
        // Here they are one folder.
        return;
    }
    let music = dir.path().join("Music");
    let mut session = adopted(dir.path());
    let written = ["Music/Artist/01.mp3", "Music/artist/01.mp3"];
    for path in written {
        put(&mut session, path, b"a", None).unwrap();
    }
    for sidecar in ["._Artist", "._artist"] {
        fs::write(music.join(sidecar), APPLE_DOUBLE).unwrap();
    }
    let found = session
        .clear_sidecars(&ALLOWED, &written.map(keyed))
        .unwrap();
    assert_eq!(
        found,
        Sidecars {
            removed: 2,
            left: 0
        }
    );
    for sidecar in ["._Artist", "._artist"] {
        assert!(!music.join(sidecar).exists(), "{sidecar}");
    }
}

#[test]
fn a_forgotten_devices_staging_folder_that_holds_anything_keeps_its_sidecar() {
    let dir = scratch();
    let own = dir.path().join(".ritornel");
    let mut session = adopted(dir.path());
    fs::write(own.join("tmp/note.txt"), b"theirs").unwrap();
    fs::write(own.join("._tmp"), APPLE_DOUBLE).unwrap();
    session.remove_marker(&ALLOWED, Marker::Root).unwrap();
    assert!(!own.join("root.json").exists());
    assert_eq!(fs::read(own.join("tmp/note.txt")).unwrap(), b"theirs");
    assert_eq!(fs::read(own.join("._tmp")).unwrap(), APPLE_DOUBLE);
}

#[test]
fn remove_marker_without_a_marker_does_not_delete_a_staging_sidecar() {
    let dir = scratch();
    let own = dir.path().join(".ritornel");
    let mut session = adopted(dir.path());
    fs::remove_file(own.join("root.json")).unwrap();
    fs::write(own.join("._tmp"), APPLE_DOUBLE).unwrap();
    session.remove_marker(&ALLOWED, Marker::Root).unwrap();
    assert_eq!(fs::read(own.join("._tmp")).unwrap(), APPLE_DOUBLE);
}

#[test]
fn a_folder_beside_what_only_has_its_sidecars_name_is_not_tidied_away() {
    let dir = scratch();
    let music = dir.path().join("Music");
    let elsewhere = scratch();
    let target = elsewhere.path().join("double");
    fs::write(&target, APPLE_DOUBLE).unwrap();
    let mut session = adopted(dir.path());
    for album in ["Album", "Linked", "Tagged"] {
        put(&mut session, &format!("Music/{album}/01.mp3"), b"a", None).unwrap();
    }
    fs::write(music.join("._Album"), b"theirs").unwrap();
    link(&target, &music.join("._Linked"));
    fs::write(music.join("._Tagged"), APPLE_DOUBLE).unwrap();
    for album in ["Album", "Linked", "Tagged"] {
        let key = keyed(&format!("Music/{album}/01.mp3"));
        let signature = session.signature(&key).unwrap();
        session.delete(&ALLOWED, &key, signature).unwrap();
    }
    assert!(music.join("Album").is_dir());
    assert_eq!(fs::read(music.join("._Album")).unwrap(), b"theirs");
    assert!(music.join("Linked").is_dir());
    assert!(music.join("._Linked").symlink_metadata().is_ok());
    // The system's own keeps nothing.
    assert!(!music.join("Tagged").exists());
}

#[test]
fn a_folder_whose_name_leaves_no_room_for_a_sidecars_is_tidied_away() {
    let dir = scratch();
    let album = "a".repeat(255);
    let mut session = adopted(dir.path());
    let path = format!("Music/{album}/1");
    if put(&mut session, &path, b"a", None).is_err() {
        // Here no name, or no path, is that long.
        return;
    }
    let key = keyed(&path);
    let signature = session.signature(&key).unwrap();
    session.delete(&ALLOWED, &key, signature).unwrap();
    assert!(!dir.path().join("Music").join(album).exists());
}

#[test]
fn a_log_is_read_by_its_name_alone() {
    let dir = scratch();
    fs::create_dir_all(dir.path().join(".player")).unwrap();
    fs::write(dir.path().join(".player/plays.log"), b"one\ntwo\n").unwrap();
    let mut session = adopted(dir.path());
    assert_eq!(
        session.play_logs().unwrap(),
        [PlayLog {
            name: "plays.log".to_owned(),
            bytes: 8
        }]
    );
    assert_eq!(
        session.read_play_log("plays.log", 4, 100).unwrap(),
        b"two\n"
    );
    assert!(session.read_play_log(".player/plays.log", 0, 1).is_err());
}

/// The root cannot be moved away on Windows while a session holds it.
#[cfg(unix)]
#[test]
fn a_volume_taken_away_is_detached_and_another_in_its_place_is_not_touched() {
    let dir = scratch();
    let root = dir.path().join("volume");
    fs::create_dir(&root).unwrap();
    let mut session = adopted(&root);
    put(&mut session, "Music/a.mp3", b"first", None).unwrap();
    let signature = expected(b"first").signature;
    let gone = |done: Result<()>| matches!(done, Err(DeviceError::Detached));
    let refused = |session: &mut MountedSession<Plain>| {
        let key = keyed("Music/a.mp3");
        assert!(gone(session.stat(std::slice::from_ref(&key)).map(drop)));
        assert!(gone(session.signature(&key).map(drop)));
        assert!(gone(session.whole(&key).map(drop)));
        assert!(gone(session.read_range(&key, 0, 1).map(drop)));
        assert!(gone(session.read_marker(Marker::Root).map(drop)));
        assert!(gone(session.storage().map(drop)));
        assert!(gone(put(session, "Music/b.mp3", b"b", None).map(drop)));
        assert!(gone(session.delete(&ALLOWED, &key, signature)));
        assert!(gone(session.write_marker(
            &ALLOWED,
            Marker::Root,
            &marker().to_text()
        )));
        assert!(gone(session.clear_partial(&ALLOWED)));
    };
    let away = dir.path().join("away");
    fs::rename(&root, &away).unwrap();
    refused(&mut session);
    // Another volume at the same place, with the same files and marker.
    fs::create_dir(&root).unwrap();
    let mut other = adopted(&root);
    put(&mut other, "Music/a.mp3", b"first", None).unwrap();
    refused(&mut session);
    for volume in [&root, &away] {
        assert_eq!(fs::read(volume.join("Music/a.mp3")).unwrap(), b"first");
        assert!(!volume.join("Music/b.mp3").exists());
    }
    // Put back, it is the one that was held.
    drop(other);
    fs::remove_dir_all(&root).unwrap();
    fs::rename(&away, &root).unwrap();
    session
        .delete(&ALLOWED, &keyed("Music/a.mp3"), signature)
        .unwrap();
}

/// Windows refuses to move a folder a session holds.
#[cfg(windows)]
#[test]
fn a_root_that_is_held_is_not_moved() {
    let dir = scratch();
    let root = dir.path().join("volume");
    fs::create_dir(&root).unwrap();
    let session = adopted(&root);
    let away = dir.path().join("away");
    assert!(fs::rename(&root, &away).is_err());
    drop(session);
    fs::rename(&root, &away).unwrap();
}

#[test]
fn a_file_is_told_whole_where_its_ends_do_not_tell_it() {
    let dir = scratch();
    let mut session = adopted(dir.path());
    let mut bytes = vec![3; 3 * SAMPLE_BYTES as usize];
    let before = expected(&bytes);
    put(&mut session, "Music/a.mp3", &bytes, None).unwrap();
    let key = keyed("Music/a.mp3");
    assert_eq!(session.whole(&key).unwrap(), before);
    bytes[(SAMPLE_BYTES + 9) as usize] = 4;
    fs::write(dir.path().join("Music/a.mp3"), &bytes).unwrap();
    let after = session.whole(&key).unwrap();
    assert_eq!(after.signature, before.signature);
    assert_ne!(after.digest, before.digest);
    assert_eq!(after, expected(&bytes));
}

#[test]
fn what_an_earlier_run_staged_is_passed_over_until_it_may_be_cleared() {
    let dir = scratch();
    let staging = dir.path().join(".ritornel/tmp");
    fs::create_dir_all(&staging).unwrap();
    for part in ["1.part", "2.part"] {
        fs::write(staging.join(part), b"half").unwrap();
    }
    // Nothing may be cleared before the marker is written, and it is.
    let mut session = session(dir.path());
    inventory(&mut session, INVENTORY);
    assert!(session.clear_partial(&ALLOWED).is_err());
    session
        .write_marker(&ALLOWED, Marker::Root, &marker().to_text())
        .unwrap();
    put(&mut session, "Music/a.mp3", b"a", None).unwrap();
    // A put that fails leaves what is not its own.
    let mut short = &b"b"[..];
    let failed = session.put(
        &ALLOWED,
        Put {
            path: &at("Music/b.mp3"),
            expected: expected(b"bb"),
            replaces: None,
            metadata: None,
            reader: &mut short,
        },
        &Going,
    );
    assert!(failed.is_err());
    assert_eq!(parts_left(dir.path()), 2);
    session.clear_partial(&ALLOWED).unwrap();
    assert_eq!(parts_left(dir.path()), 0);
}

#[test]
fn only_a_volume_that_can_be_taken_away_is_ejected_and_by_its_host() {
    struct Ejects;
    impl Eject for Ejects {
        fn eject(&self, _: &Volume) -> io::Result<()> {
            Ok(())
        }
    }
    let dir = scratch();
    let open = |removable, eject: Option<Arc<dyn Eject>>| {
        let volume = Volume {
            removable,
            ..volume(dir.path())
        };
        Box::new(MountedSession::open(&volume, Plain, eject).unwrap())
    };
    assert!(
        open(true, Some(Arc::new(Ejects)))
            .close(Close::Eject)
            .is_ok()
    );
    for session in [open(true, None), open(false, Some(Arc::new(Ejects)))] {
        assert!(matches!(
            session.close(Close::Eject),
            Err(DeviceError::Unsupported)
        ));
    }
    assert!(open(false, None).close(Close::Keep).is_ok());
}

#[cfg(unix)]
#[test]
fn a_name_no_host_can_be_trusted_with_is_listed_and_never_opened() {
    let dir = scratch();
    fs::create_dir(dir.path().join("Music")).unwrap();
    for name in ["NUL.mp3", "a.mp3.", "back\\slash.mp3"] {
        fs::write(dir.path().join("Music").join(name), b"theirs").unwrap();
    }
    let mut session = adopted(dir.path());
    let objects = inventory(&mut session, INVENTORY);
    let listed: Vec<_> = objects.iter().map(|one| one.path.as_str()).collect();
    assert_eq!(
        listed,
        [
            "Music/NUL.mp3",
            "Music/a.mp3.",
            "Music/back\u{fffd}slash.mp3"
        ]
    );
    for object in &objects {
        assert!(session.read_range(&object.key, 0, 1).is_err());
        let signature = expected(b"theirs").signature;
        assert!(session.delete(&ALLOWED, &object.key, signature).is_err());
    }
    assert_eq!(inventory(&mut session, INVENTORY).len(), 3);
}

#[cfg(target_os = "linux")]
#[test]
fn non_utf8_entry_in_inventory_is_rejected_and_omitted_from_names() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let dir = scratch();
    let music = dir.path().join("Music");
    fs::create_dir(&music).unwrap();
    fs::write(music.join(OsStr::from_bytes(b"bad\x80.mp3")), b"one").unwrap();
    fs::write(music.join(OsStr::from_bytes(b"bad\xff.mp3")), b"two").unwrap();
    fs::write(music.join("ok.mp3"), b"ok").unwrap();

    let mut session = session(dir.path());
    let names = session.files.names("Music").unwrap();
    assert_eq!(names, ["ok.mp3"]);
    let scope = InventoryScope {
        inventory: INVENTORY,
        music_root: ObjectPath::new("Music"),
    };
    let err = session
        .inventory(&scope, None, &|| false)
        .expect_err("non-UTF-8 entry in music root must fail inventory");
    assert!(
        matches!(err, DeviceError::Io(ref io) if io.kind() == io::ErrorKind::InvalidData),
        "expected InvalidData IO error, got {err:?}"
    );
    assert!(
        err.to_string().contains("bad"),
        "error should name the escaped entry: {err}"
    );

    // Non-UTF-8 subfolders must also fail rather than getting lossy names.
    let sub_dir = scratch();
    let sub_music = sub_dir.path().join("Music");
    fs::create_dir(&sub_music).unwrap();
    fs::create_dir(sub_music.join(OsStr::from_bytes(b"album\x80"))).unwrap();
    let mut sub_session = self::session(sub_dir.path());
    let sub_err = sub_session
        .inventory(&scope, None, &|| false)
        .expect_err("non-UTF-8 subfolder must fail inventory");
    assert!(
        matches!(sub_err, DeviceError::Io(ref io) if io.kind() == io::ErrorKind::InvalidData),
        "expected InvalidData IO error for subfolder, got {sub_err:?}"
    );
    assert!(
        sub_err.to_string().contains("album"),
        "error should name the escaped subfolder: {sub_err}"
    );
}

#[test]
fn names_fold_as_a_filesystem_that_ignores_case_does() {
    for (a, b) in [
        ("\u{3c3}", "\u{3c2}"),
        ("\u{3a3}", "\u{3c2}"),
        ("SONG", "song"),
        ("Caf\u{e9}", "CAFE\u{301}"),
        ("\u{b5}", "\u{3bc}"),
        ("\u{df}", "\u{1e9e}"),
        ("K", "\u{212a}"),
    ] {
        assert_eq!(folded(a), folded(b), "{a} {b}");
    }
    assert_ne!(folded("a"), folded("\u{e1}"));
}

#[test]
fn on_disk_rounds_up_to_whole_clusters() {
    assert_eq!(on_disk(1, 16_384), 16_384);
    assert_eq!(on_disk(16_385, 16_384), 32_768);
    assert_eq!(on_disk(0, 16_384), 0);
    // A cluster nobody knows the size of.
    assert_eq!(on_disk(5, 0), 5);
}
