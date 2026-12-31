//! Every outcome of a plan, from states made up for the purpose.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use ritornel_contract::{
    DeviceBasis, DeviceChoice, DeviceHow, DeviceWhenFull, Format, SyncActionKind as Kind,
    SyncActionReason as Reason,
};
use ritornel_device::{Digest, Object, ObjectKey, ObjectKeyKind, ObjectPath, Signature, Storage};

use crate::Id;
use crate::sync::*;
use crate::transcode::{AudioAsset, Codec, ProjectionKey, Sent, Tags, projection_key};

const CLUSTER: u64 = 1_000;
const SOURCE: Id = Id::from_bytes([0xa0; 16]);

/// What a track's file is told by: its audio, its title and its picture.
fn key(n: i64, title: &str, codec: Codec, cover: u8) -> ProjectionKey {
    projection_key(
        AudioAsset {
            scheme: 1,
            hash: blake3::hash(&n.to_be_bytes()),
        },
        Sent::AsIs(codec),
        &Tags {
            title: Some(title.to_owned()),
            ..Tags::default()
        },
        Some((blake3::hash(&[cover]), 500)),
        false,
    )
    .unwrap()
}

fn format(codec: Codec) -> Format {
    Format {
        codec: codec.extension().to_owned(),
        lossless: codec == Codec::Flac,
        bit_depth: None,
        sample_rate_hz: 44_100,
        bitrate_kbps: None,
    }
}

fn id(n: i64) -> Id {
    Id::from_bytes([u8::try_from(n).unwrap(); 16])
}

fn made(n: i64, bytes: u64) -> Made {
    Made {
        key: key(n, "Kites", Codec::Flac, 1),
        codec: Codec::Flac,
        how: DeviceHow::AsIs,
        size: FileSize { bytes, exact: true },
        encode_ms: 0,
        item: n,
        revision: n,
        from: format(Codec::Flac),
        to: format(Codec::Flac),
    }
}

fn path(n: i64) -> String {
    format!("Music/Moss Arcade/Tin Weather/{n:02} Kites.flac")
}

fn keyed(path: &str) -> ObjectKey {
    ObjectKey::Path(ObjectPath::new(path).unwrap())
}

fn action_path(action: &Action) -> Option<String> {
    action
        .destination
        .as_ref()
        .and_then(Destination::upload_path)
        .map(|path| path.as_str().to_owned())
}

fn sig(bytes: u64, n: u8) -> Signature {
    Signature {
        bytes,
        sampled: Digest([n; 32]),
    }
}

/// Three states, in the making.
struct States {
    units: Vec<Unit>,
    tracks: HashMap<i64, Track>,
    baselines: Vec<Baseline>,
    seen: Seen,
    storage: Storage,
    settings: Settings,
    choices: Vec<Choice>,
    masters: HashMap<i64, Master>,
    speed: Speed,
}

impl States {
    fn new() -> Self {
        Self {
            units: Vec::new(),
            tracks: HashMap::new(),
            baselines: Vec::new(),
            seen: Seen::default(),
            storage: Storage {
                total_bytes: 1_000_000,
                free_bytes: 500_000,
                cluster_bytes: CLUSTER,
            },
            settings: Settings {
                reserve_bytes: Some(0),
                limit_bytes: None,
                when_full: DeviceWhenFull::Ask,
            },
            choices: Vec::new(),
            masters: HashMap::new(),
            speed: Speed {
                write_bps: 5_000_000,
                encode_rate: 100.0,
            },
        }
    }

    /// Wants track `n`, in a unit of its own.
    fn want(&mut self, n: i64, file: Result<Made, Unmade>) -> &mut Self {
        self.units.push(Unit {
            rule: SOURCE,
            tracks: vec![n],
        });
        self.tracks.insert(
            n,
            Track {
                appearance: n,
                id: id(n),
                album: Some(id(99)),
                names: Names {
                    album_artist: Some("Moss Arcade".to_owned()),
                    album: Some("Tin Weather".to_owned()),
                    title: Some("Kites".to_owned()),
                    disc: None,
                    track: u32::try_from(n).ok(),
                },
                file,
            },
        );
        self
    }

    /// Track `n` was written, `bytes` long, as it would be now.
    fn wrote(&mut self, n: i64, bytes: u64) -> &mut Self {
        self.baselines.push(Baseline {
            object: 100 + n,
            appearance: n,
            id: id(n),
            album: Some(id(99)),
            object_key: keyed(&path(n)),
            key: key(n, "Kites", Codec::Flac, 1),
            signature: sig(bytes, u8::try_from(n).unwrap()),
        });
        self
    }

    fn see(&mut self, path: &str, bytes: u64) -> &mut Self {
        self.seen.objects.push(Object {
            key: keyed(path),
            path: path.to_owned(),
            bytes,
            modified_ms: Some(7),
        });
        self
    }

    /// Track `n` was written and is there.
    fn holds(&mut self, n: i64, bytes: u64) -> &mut Self {
        self.wrote(n, bytes).see(&path(n), bytes)
    }

    fn absent(&mut self, n: i64) -> &mut Self {
        self.seen.asked.insert(keyed(&path(n)), None);
        self
    }

    fn plan(&self) -> Plan {
        self.plan_with_kind(ObjectKeyKind::Path)
    }

    fn plan_with_kind(&self, key_kind: ObjectKeyKind) -> Plan {
        self.plan_with_mode(key_kind, ritornel_device::MetadataMode::Embedded)
    }

    fn plan_with_mode(
        &self,
        key_kind: ObjectKeyKind,
        metadata_mode: ritornel_device::MetadataMode,
    ) -> Plan {
        Plan::of(&Inputs {
            target: id(1),
            key_kind,
            metadata_mode,
            naming: Naming {
                music_root: "Music",
                prefix_bytes: 0,
                max_bytes: 250,
            },
            units: &self.units,
            tracks: &self.tracks,
            baselines: &self.baselines,
            seen: &self.seen,
            basis: DeviceBasis::Live,
            storage: self.storage,
            settings: self.settings,
            choices: &self.choices,
            speed: self.speed,
            master: &|appearance| {
                self.masters
                    .get(&appearance)
                    .copied()
                    .unwrap_or(Master::Here)
            },
        })
    }

    /// Each action: what it does, why, and to what.
    fn told(&self) -> Vec<(Kind, Reason, i64)> {
        told(&self.plan())
    }

    fn choose(&mut self, choice: DeviceChoice) {
        let conflict = self
            .plan()
            .actions
            .into_iter()
            .find(|action| action.kind == Kind::Conflict)
            .unwrap();
        let shown = conflict.conflict.unwrap();
        self.choices.push(Choice {
            action: conflict.id,
            signature: signature_text(&shown.signature.unwrap()),
            choice,
            offered: shown.library_bytes.is_some(),
        });
    }
}

fn told(plan: &Plan) -> Vec<(Kind, Reason, i64)> {
    plan.actions
        .iter()
        .map(|action| {
            (
                action.kind,
                action.reason.clone(),
                action.appearance.unwrap_or_default(),
            )
        })
        .collect()
}

#[test]
fn what_is_wanted_and_not_there_is_added_and_a_second_run_does_nothing() {
    let mut first = States::new();
    for n in 1..=3 {
        first.want(n, Ok(made(n, 4_500)));
    }
    let plan = first.plan();
    assert_eq!(
        told(&plan),
        [
            (Kind::Add, Reason::Rule, 1),
            (Kind::Add, Reason::Rule, 2),
            (Kind::Add, Reason::Rule, 3)
        ]
    );
    let add = &plan.actions[1];
    assert_eq!(action_path(add), Some(path(2)));
    assert_eq!((add.rule, add.album), (Some(SOURCE), Some(id(99))));
    assert_eq!((add.expect_old, &add.old), (None, &None));
    assert_eq!(plan.figures.to_copy_bytes, 13_500);
    // Each is five clusters.
    assert_eq!(plan.figures.free_after_bytes, 500_000 - 15_000);
    assert!(plan.fits && plan.figures.exact && plan.close.is_empty());
    let mut second = States::new();
    for n in 1..=3 {
        second.want(n, Ok(made(n, 4_500))).holds(n, 4_500);
    }
    let plan = second.plan();
    assert!(plan.actions.is_empty() && plan.close.is_empty());
    assert_eq!((plan.figures.to_copy_bytes, plan.managed), (0, 3));
    assert_eq!(plan.figures.estimated_ms, 0);
    assert_ne!(plan.fingerprint(), first.plan().fingerprint());
    // The second run opens no file, and asks whether none is there.
    assert_eq!(plan, {
        for n in 1..=3 {
            second.masters.insert(n, Master::Gone);
        }
        second.plan()
    });
}

#[test]
fn a_file_is_replaced_for_the_most_that_changed_and_keeps_its_path_but_for_its_format() {
    for (n, new, reason) in [
        (1, key(1, "Lanterns", Codec::Flac, 1), Reason::Tags),
        (1, key(1, "Kites", Codec::Flac, 2), Reason::Cover),
        (1, key(1, "Lanterns", Codec::Flac, 2), Reason::Tags),
        (1, key(9, "Lanterns", Codec::Flac, 2), Reason::Audio),
    ] {
        let mut states = States::new();
        let mut file = made(n, 4_500);
        file.key = new;
        states.want(n, Ok(file)).holds(n, 4_600);
        let plan = states.plan();
        assert_eq!(told(&plan), [(Kind::Replace, reason.clone(), 1)]);
        let replace = &plan.actions[0];
        assert_eq!(action_path(replace), Some(path(1)));
        assert_eq!(replace.old, Some((101, keyed(&path(1)))));
        assert_eq!(replace.expect_old, Some(sig(4_600, 1)));
        assert_eq!(
            plan.to_do(true).count(),
            usize::from(reason == Reason::Audio)
        );
        assert_eq!(plan.to_do(false).count(), 1);
    }
    let mut states = States::new();
    let mut file = made(1, 4_500);
    (file.key, file.codec) = (key(1, "Kites", Codec::Mp3, 1), Codec::Mp3);
    states.want(1, Ok(file)).holds(1, 4_600);
    let plan = states.plan();
    assert_eq!(told(&plan), [(Kind::Replace, Reason::Format, 1)]);
    assert_eq!(
        action_path(&plan.actions[0]).as_deref(),
        Some("Music/Moss Arcade/Tin Weather/01 Kites.mp3")
    );
    assert_eq!(plan.actions[0].old, Some((101, keyed(&path(1)))));
}

#[test]
fn a_missing_file_is_added_again_only_once_it_was_asked_for_by_name() {
    let mut states = States::new();
    states.want(1, Ok(made(1, 4_500))).wrote(1, 4_500);
    states.wrote(2, 4_500);
    // Not listed, and not asked for: nothing is said of either.
    assert!(states.plan().actions.is_empty());
    assert_eq!(
        reads_needed(&states.baselines, &states.seen.objects, &BTreeSet::new()),
        (vec![keyed(&path(1)), keyed(&path(2))], Vec::new())
    );
    states.absent(1).absent(2);
    let plan = states.plan();
    assert_eq!(told(&plan), [(Kind::Add, Reason::Rule, 1)]);
    assert_eq!(
        action_path(&plan.actions[0]),
        Some(path(1)),
        "it goes where it was"
    );
    let missing = |object| Closing {
        object,
        reason: EndReason::Missing,
    };
    assert_eq!(plan.close, [missing(101), missing(102)]);
    assert_eq!(plan.missing_or_unwanted, 2);
    // Asked for by name, it is there after all.
    let object = Object {
        key: keyed(&path(1)),
        path: path(1),
        bytes: 4_500,
        modified_ms: None,
    };
    states.seen.asked.insert(keyed(&path(1)), Some(object));
    assert_eq!(states.plan().close, [missing(102)]);
}

#[test]
fn what_is_wanted_no_more_is_removed_only_while_its_master_is_there() {
    for (master, kind, reason) in [
        (Master::Here, Kind::Remove, Reason::NotWanted),
        (
            Master::Unreachable,
            Kind::Blocked,
            Reason::MasterUnavailable,
        ),
        (Master::Gone, Kind::Conflict, Reason::MasterGone),
    ] {
        let mut states = States::new();
        states.holds(1, 4_500).masters.insert(1, master);
        let plan = states.plan();
        assert_eq!(told(&plan), [(kind, reason, 1)]);
        assert!(plan.close.is_empty());
        assert_eq!(
            plan.to_do(false).count(),
            usize::from(master == Master::Here)
        );
        // One that goes must be what was written.
        let expected = (kind == Kind::Remove).then(|| sig(4_500, 1));
        assert_eq!(plan.actions[0].expect_old, expected);
    }
}

#[test]
fn a_changed_file_waits_for_a_choice_bound_to_the_file_that_was_shown() {
    let mut states = States::new();
    states
        .want(1, Ok(made(1, 4_500)))
        .wrote(1, 4_500)
        .see(&path(1), 9_000);
    let changed = [(Kind::Conflict, Reason::ChangedOnDevice, 1)];
    let (asked, signed) = reads_needed(&states.baselines, &states.seen.objects, &BTreeSet::new());
    assert_eq!((asked.len(), signed), (0, vec![keyed(&path(1))]));
    // Unread, it can be chosen about by no one.
    let plan = states.plan();
    assert_eq!(told(&plan), changed);
    assert_eq!(plan.actions[0].conflict.as_ref().unwrap().signature, None);
    states
        .seen
        .signed
        .insert(keyed(&path(1)), Some(sig(9_000, 50)));
    let plan = states.plan();
    let conflict = plan.actions[0].conflict.clone().unwrap();
    assert_eq!(
        (
            conflict.library_bytes,
            conflict.device_bytes,
            conflict.device_ms
        ),
        (Some(4_500), 9_000, Some(7))
    );
    assert_eq!(plan.counts.conflict.tracks, 1);
    let choose = |choice| {
        let mut states = States {
            units: states.units.clone(),
            tracks: states.tracks.clone(),
            baselines: states.baselines.clone(),
            seen: states.seen.clone(),
            ..States::new()
        };
        states.choose(choice);
        states
    };
    // The library's takes its place, and destroys that file and no other.
    let library = choose(DeviceChoice::KeepLibrary);
    let plan = library.plan();
    assert_eq!(told(&plan), [(Kind::Replace, Reason::ChangedOnDevice, 1)]);
    assert_eq!(plan.actions[0].expect_old, Some(sig(9_000, 50)));
    // The device's stays, and what is still wanted there is blocked by it.
    let device = choose(DeviceChoice::KeepDevice);
    let plan = device.plan();
    assert_eq!(told(&plan), [(Kind::Blocked, Reason::PathTaken, 1)]);
    assert_eq!(
        plan.close,
        [Closing {
            object: 101,
            reason: EndReason::Unmanaged
        }]
    );
    assert_eq!(plan.unmanaged.len(), 1);
    // Nothing, for now.
    let skip = choose(DeviceChoice::Skip);
    let plan = skip.plan();
    assert_eq!(told(&plan), changed);
    assert!(breakers(&plan, &skip.settings).is_empty());
    assert_eq!(
        breakers(&states.plan(), &states.settings),
        [Breaker::Conflict]
    );
    // It changed again since it was shown: the choice says nothing.
    for mut states in [library, device, skip] {
        states
            .seen
            .signed
            .insert(keyed(&path(1)), Some(sig(9_000, 51)));
        let plan = states.plan();
        assert_eq!(told(&plan), changed);
        assert_eq!(plan.actions[0].conflict.as_ref().unwrap().choice, None);
    }
}

#[test]
fn a_file_of_the_same_length_that_an_earlier_run_doubted_is_a_conflict_too() {
    let mut states = States::new();
    states.want(1, Ok(made(1, 4_500))).holds(1, 4_500);
    let doubted = BTreeSet::from([keyed(&path(1))]);
    let (_, signed) = reads_needed(&states.baselines, &states.seen.objects, &doubted);
    assert_eq!(signed, [keyed(&path(1))]);
    states.seen.signed.insert(keyed(&path(1)), None);
    let plan = states.plan();
    assert_eq!(told(&plan), [(Kind::Conflict, Reason::ChangedOnDevice, 1)]);
    assert_eq!(plan.actions[0].conflict.as_ref().unwrap().signature, None);
    assert!(
        states
            .seen
            .changed_objects(&states.baselines)
            .contains(&101)
    );
    states
        .seen
        .signed
        .insert(keyed(&path(1)), Some(sig(4_500, 1)));
    assert!(states.plan().actions.is_empty());
    states
        .seen
        .signed
        .insert(keyed(&path(1)), Some(sig(4_500, 2)));
    assert_eq!(
        states.told(),
        [(Kind::Conflict, Reason::ChangedOnDevice, 1)]
    );
}

#[test]
fn a_conflict_over_a_file_that_is_not_wanted_is_settled_by_its_choice() {
    let of = |gone: bool, choice| {
        let mut states = States::new();
        if gone {
            states.holds(1, 4_500).masters.insert(1, Master::Gone);
        } else {
            states.wrote(1, 4_500).see(&path(1), 9_000);
            states
                .seen
                .signed
                .insert(keyed(&path(1)), Some(sig(9_000, 50)));
        }
        states.choose(choice);
        states.plan()
    };
    for (gone, shown, reason) in [
        (true, sig(4_500, 1), Reason::MasterGone),
        (false, sig(9_000, 50), Reason::ChangedOnDevice),
    ] {
        let removed = of(gone, DeviceChoice::KeepLibrary);
        assert_eq!(told(&removed), [(Kind::Remove, reason.clone(), 1)]);
        assert_eq!(removed.actions[0].expect_old, Some(shown));
        let kept = of(gone, DeviceChoice::KeepDevice);
        assert!(kept.actions.is_empty());
        assert_eq!(kept.close[0].reason, EndReason::Unmanaged);
        let skipped = of(gone, DeviceChoice::Skip);
        assert_eq!(told(&skipped), [(Kind::Conflict, reason, 1)]);
        assert!(skipped.close.is_empty());
    }
}

/// Track 1 was changed on the device, and a person chose the library's file
/// for it while the rules wanted it.
fn overruled() -> States {
    let mut states = States::new();
    states
        .want(1, Ok(made(1, 4_500)))
        .wrote(1, 4_500)
        .see(&path(1), 9_000);
    let found = Some(sig(9_000, 50));
    states.seen.signed.insert(keyed(&path(1)), found);
    states.choose(DeviceChoice::KeepLibrary);
    assert_eq!(states.told(), [(Kind::Replace, Reason::ChangedOnDevice, 1)]);
    states
}

#[test]
fn last_copy_is_not_cut_for_want_of_room_after_the_librarys_file_was_chosen() {
    let mut states = overruled();
    // Two others come before it, and the second does not fit.
    states
        .want(2, Ok(made(2, 4_500)))
        .want(3, Ok(made(3, 9_000)));
    states.units.rotate_left(1);
    states.storage.free_bytes = 0;
    states.settings.when_full = DeviceWhenFull::Fill;
    // With its master there it gives way, and can be made again.
    assert_eq!(
        states.told(),
        [
            (Kind::Remove, Reason::ChangedOnDevice, 1),
            (Kind::Add, Reason::Rule, 2)
        ]
    );
    // Without, it stays, and nothing is given the room it takes.
    states.masters.insert(1, Master::Gone);
    let plan = states.plan();
    assert_eq!(told(&plan), [(Kind::Conflict, Reason::MasterGone, 1)]);
    assert_eq!(plan.to_do(false).count(), 0);
    assert!(!plan.fits && plan.close.is_empty());
    // Nor where no rule wants it any more.
    states.units.retain(|unit| unit.tracks != [1]);
    assert_eq!(states.told(), [(Kind::Conflict, Reason::MasterGone, 1)]);
}

#[test]
fn choice_of_the_librarys_file_removes_nothing_once_its_master_is_gone() {
    for (master, kind, reason) in [
        (Master::Here, Kind::Remove, Reason::ChangedOnDevice),
        (
            Master::Unreachable,
            Kind::Blocked,
            Reason::MasterUnavailable,
        ),
        (Master::Gone, Kind::Conflict, Reason::MasterGone),
    ] {
        let mut states = overruled();
        states.masters.insert(1, master);
        // Wanted still, it is replaced or it stays.
        let replaced = states.plan().to_do(false).count();
        assert_eq!(replaced, usize::from(master == Master::Here));
        states.units.clear();
        let plan = states.plan();
        assert_eq!(told(&plan), [(kind, reason, 1)]);
        assert_eq!(plan.actions[0].size.bytes, 9_000);
        let after = plan.room.after.unwrap().free_bytes;
        assert_eq!(after > 500_000, master == Master::Here, "{master:?}");
    }
}

#[test]
fn person_who_is_asked_again_about_a_last_copy_is_asked_once() {
    let asked = || {
        let mut states = overruled();
        states.units.clear();
        states.masters.insert(1, Master::Gone);
        let conflict = states.plan().actions[0].conflict.clone().unwrap();
        assert_eq!((conflict.library_bytes, conflict.choice), (None, None));
        assert_eq!(conflict.signature, Some(sig(9_000, 50)));
        assert_eq!(
            breakers(&states.plan(), &states.settings),
            [Breaker::Conflict]
        );
        states
    };
    for (choice, done, closed) in [
        (
            DeviceChoice::KeepLibrary,
            Some((Kind::Remove, Reason::MasterGone, 1)),
            0,
        ),
        (DeviceChoice::KeepDevice, None, 1),
        (
            DeviceChoice::Skip,
            Some((Kind::Conflict, Reason::ChangedOnDevice, 1)),
            0,
        ),
    ] {
        let mut states = asked();
        states.choose(choice);
        let plan = states.plan();
        assert_eq!(told(&plan), Vec::from_iter(done), "{choice:?}");
        assert_eq!(plan.close.len(), closed, "{choice:?}");
        assert!(breakers(&plan, &states.settings).is_empty(), "{choice:?}");
    }
}

#[test]
fn changed_file_that_no_rule_wants_goes_when_a_person_removes_it() {
    for (master, reason) in [
        (Master::Here, Reason::ChangedOnDevice),
        (Master::Gone, Reason::MasterGone),
    ] {
        // Whether its master went before the choice or after it.
        for before in [true, false] {
            let mut states = States::new();
            states.wrote(1, 4_500).see(&path(1), 9_000);
            let found = Some(sig(9_000, 50));
            states.seen.signed.insert(keyed(&path(1)), found);
            if before {
                states.masters.insert(1, master);
            }
            states.choose(DeviceChoice::KeepLibrary);
            states.masters.insert(1, master);
            let plan = states.plan();
            assert_eq!(told(&plan), [(Kind::Remove, reason.clone(), 1)]);
            assert_eq!(plan.actions[0].expect_old, found);
        }
    }
}

#[test]
fn what_cannot_be_written_is_blocked_and_what_is_there_stays() {
    // Nothing to write it from, or in no format the device plays.
    for (why, reason) in [
        (Unmade::NoMaster, Reason::NoMaster),
        (Unmade::NoFormat, Reason::NoFormat),
    ] {
        let mut states = States::new();
        states.want(1, Err(why)).holds(1, 4_500).want(2, Err(why));
        let plan = states.plan();
        assert_eq!(
            told(&plan),
            [
                (Kind::Blocked, reason.clone(), 1),
                (Kind::Blocked, reason, 2)
            ]
        );
        assert!(plan.close.is_empty());
    }
    // Its master is away, or was lost since the last scan.
    for (master, reason) in [
        (Master::Unreachable, Reason::MasterUnavailable),
        (Master::Gone, Reason::NoMaster),
    ] {
        let mut states = States::new();
        let mut retagged = made(1, 4_500);
        retagged.key = key(1, "Lanterns", Codec::Flac, 1);
        states.want(1, Ok(retagged)).holds(1, 4_500);
        states.want(2, Ok(made(2, 4_500)));
        states.masters.extend([(1, master), (2, master)]);
        assert_eq!(
            states.told(),
            [
                (Kind::Blocked, reason.clone(), 1),
                (Kind::Blocked, reason, 2)
            ]
        );
    }
    // A file Ritornel did not write is where it would go, whatever its case.
    for taken in [path(1), path(1).to_uppercase()] {
        let mut states = States::new();
        states.want(1, Ok(made(1, 4_500))).see(&taken, 10);
        let plan = states.plan();
        assert_eq!(told(&plan), [(Kind::Blocked, Reason::PathTaken, 1)]);
        assert_eq!(plan.unmanaged.len(), 1);
    }
}

#[test]
fn a_file_in_the_place_of_a_folder_is_in_the_way_before_a_run_is_frozen() {
    for taken in [
        "Music/Moss Arcade",
        "Music/moss arcade/TIN WEATHER",
        "Music",
    ] {
        let mut states = States::new();
        states.want(1, Ok(made(1, 4_500))).see(taken, 10);
        assert_eq!(
            states.told(),
            [(Kind::Blocked, Reason::PathTaken, 1)],
            "{taken}"
        );
        // Nor does one that went missing go back there.
        states.wrote(1, 4_500).absent(1);
        assert_eq!(states.told(), [(Kind::Blocked, Reason::PathTaken, 1)]);
    }
    let mut states = States::new();
    states.want(1, Ok(made(1, 4_500)));
    states.see("Music/Moss Arcade/Tin Weather II", 10);
    assert_eq!(states.told(), [(Kind::Add, Reason::Rule, 1)]);
}

#[test]
fn of_two_files_of_a_track_the_one_that_is_as_it_would_be_written_is_its_own() {
    // A replace by another format, cut short before the old file went.
    let mut states = States::new();
    let mut file = made(1, 3_000);
    (file.key, file.codec) = (key(1, "Kites", Codec::Mp3, 1), Codec::Mp3);
    states.want(1, Ok(file.clone())).holds(1, 4_500);
    let mp3 = path(1).replace(".flac", ".mp3");
    states.baselines.push(Baseline {
        object: 201,
        object_key: keyed(&mp3),
        key: file.key,
        signature: sig(3_000, 2),
        ..states.baselines[0].clone()
    });
    states.see(&mp3, 3_000);
    let plan = states.plan();
    assert_eq!(told(&plan), [(Kind::Remove, Reason::NotWanted, 1)]);
    assert_eq!(action_path(&plan.actions[0]), Some(path(1)));
    // Retagged since, it is still the one that has the audio.
    let mut retagged = file;
    retagged.key = key(1, "Lanterns", Codec::Mp3, 1);
    states.tracks.get_mut(&1).unwrap().file = Ok(retagged);
    let plan = states.plan();
    assert_eq!(
        told(&plan),
        [
            (Kind::Remove, Reason::NotWanted, 1),
            (Kind::Replace, Reason::Tags, 1)
        ]
    );
    assert_eq!(action_path(&plan.actions[1]), Some(mp3));
    // With nothing to choose by, the last written is.
    states.tracks.get_mut(&1).unwrap().file = Err(Unmade::NoMaster);
    let plan = states.plan();
    assert_eq!(action_path(&plan.actions[0]), Some(path(1)));
    assert_eq!(plan.actions[0].kind, Kind::Remove);
}

#[test]
fn a_file_given_up_to_the_device_is_unmanaged_in_the_room_after() {
    let mut states = States::new();
    states.holds(1, 4_500).masters.insert(1, Master::Gone);
    states.choose(DeviceChoice::KeepDevice);
    let plan = states.plan();
    assert_eq!(plan.room.now.managed_bytes, 5_000);
    let after = plan.room.after.unwrap();
    assert_eq!((after.managed_bytes, after.unmanaged_bytes), (0, 5_000));
    assert_eq!(after.free_bytes, 500_000);
}

#[test]
fn files_ritornel_did_not_write_are_counted_and_never_touched() {
    let mut states = States::new();
    states.holds(1, 4_500).want(1, Ok(made(1, 4_500)));
    states
        .see("Music/theirs/b.mp3", 1_500)
        .see("Music/theirs/a.mp3", 10)
        .see("Music/Moss Arcade/Tin Weather/._01 Kites.flac", 10);
    let plan = states.plan();
    assert!(plan.actions.is_empty() && plan.close.is_empty());
    let paths: Vec<_> = plan.unmanaged.iter().map(|one| one.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "Music/Moss Arcade/Tin Weather/._01 Kites.flac",
            "Music/theirs/a.mp3",
            "Music/theirs/b.mp3"
        ]
    );
    assert_eq!(plan.sidecars, 1);
    assert_eq!(plan.room.now.unmanaged_bytes, 4_000);
    assert_eq!(plan.room.now.managed_bytes, 5_000);
}

#[test]
fn a_device_that_is_away_is_planned_from_what_was_recorded_of_it() {
    let mut states = States::new();
    states.want(1, Ok(made(1, 4_500))).wrote(1, 4_500);
    states.want(2, Ok(made(2, 4_500)));
    states.wrote(3, 4_500);
    let theirs = Object {
        key: keyed(&path(2)),
        path: path(2),
        bytes: 10,
        modified_ms: None,
    };
    states.seen = Seen::as_recorded(&states.baselines, vec![theirs]);
    assert_eq!(
        states.told(),
        [
            (Kind::Remove, Reason::NotWanted, 3),
            (Kind::Blocked, Reason::PathTaken, 2)
        ]
    );
}

#[test]
fn a_name_the_device_gives_in_another_composition_is_the_same_file() {
    let mut states = States::new();
    states.want(1, Ok(made(1, 4_500))).wrote(1, 4_500);
    states.baselines[0].object_key = keyed("Music/Caf\u{e9}/01.flac");
    states.see("Music/Cafe\u{301}/01.flac", 4_500);
    let plan = states.plan();
    assert!(plan.actions.is_empty() && plan.unmanaged.is_empty());
    let (asked, _) = reads_needed(&states.baselines, &states.seen.objects, &BTreeSet::new());
    assert!(asked.is_empty());
}

#[test]
fn a_second_file_of_one_track_as_a_merge_leaves_is_removed() {
    let mut states = States::new();
    states.want(1, Ok(made(1, 4_500))).holds(1, 4_500);
    states.holds(2, 4_500);
    states.baselines[1].appearance = 1;
    let plan = states.plan();
    assert_eq!(told(&plan), [(Kind::Remove, Reason::NotWanted, 1)]);
    assert_eq!(action_path(&plan.actions[0]), Some(path(2)));
}

#[test]
fn the_cut_is_a_strict_prefix_and_what_is_cut_is_removed() {
    let mut states = States::new();
    // Room for three of five, with four and a half clusters each a file.
    states.storage.free_bytes = 10_000;
    for n in 1..=5 {
        let bytes = if n == 4 { 9_000 } else { 4_500 };
        states.want(n, Ok(made(n, bytes)));
    }
    states.holds(5, 4_500);
    let plan = states.plan();
    assert!(!plan.fits);
    // The fourth does not fit; the fifth would, and is cut all the same.
    assert_eq!(
        told(&plan),
        [
            (Kind::Remove, Reason::NotWanted, 5),
            (Kind::Add, Reason::Rule, 1),
            (Kind::Add, Reason::Rule, 2),
            (Kind::Add, Reason::Rule, 3)
        ]
    );
    assert_eq!((plan.cut.tracks, plan.cut.bytes), (2, 13_500));
    assert_eq!(plan.by_rule[0].cut.tracks, 2);
    assert_eq!(plan.by_rule[0].copy.tracks, 3);
    assert_eq!(
        plan.wanted,
        [(
            SOURCE,
            ritornel_contract::DeviceAmount {
                albums: 1,
                tracks: 5,
                bytes: 27_000,
            }
        )]
    );
    assert_eq!(
        plan.wanted_total,
        ritornel_contract::DeviceAmount {
            albums: 1,
            tracks: 5,
            bytes: 27_000,
        }
    );
    // Two sources claiming tracks from the same album count that album once in wanted_total.
    let second_source = Id::from_bytes([9; 16]);
    states.units[0].rule = second_source;
    let split = states.plan();
    assert_eq!(split.wanted.len(), 2);
    assert_eq!(split.wanted[0].1.albums + split.wanted[1].1.albums, 2);
    assert_eq!(
        split.wanted_total,
        ritornel_contract::DeviceAmount {
            albums: 1,
            tracks: 5,
            bytes: 27_000,
        }
    );
    assert_eq!(plan.room.over_bytes, Some(29_000 - 15_000));
    assert_eq!(breakers(&plan, &states.settings), [Breaker::DoesNotFit]);
    states.settings.when_full = DeviceWhenFull::Fill;
    assert!(breakers(&states.plan(), &states.settings).is_empty());
    // An album goes whole: its second track does not fit, so it is cut.
    let mut states = States::new();
    states.storage.free_bytes = 12_000;
    for n in 1..=4 {
        states.want(n, Ok(made(n, 4_500)));
    }
    states.units = vec![
        Unit {
            rule: SOURCE,
            tracks: vec![1],
        },
        Unit {
            rule: SOURCE,
            tracks: vec![2, 3, 4],
        },
    ];
    assert_eq!(states.told(), [(Kind::Add, Reason::Rule, 1)]);
}

#[test]
fn the_room_is_what_is_free_and_managed_less_the_reserve_and_what_must_stay() {
    let plan_with = |change: &dyn Fn(&mut States)| {
        let mut states = States::new();
        states.storage.free_bytes = 10_000;
        for n in 1..=4 {
            states.want(n, Ok(made(n, 5_000)));
        }
        change(&mut states);
        let plan = states.plan();
        (plan.fits, plan.counts.add.tracks)
    };
    assert_eq!(plan_with(&|_| {}), (false, 2));
    // What is managed and not wanted makes room, as long as it can go.
    assert_eq!(
        plan_with(&|at| {
            at.holds(9, 10_000);
        }),
        (true, 4)
    );
    for master in [Master::Unreachable, Master::Gone] {
        assert_eq!(
            plan_with(&|at| {
                at.holds(9, 10_000).masters.insert(9, master);
            }),
            (false, 2)
        );
    }
    // Nor does an undecided conflict, or what Ritornel did not write.
    assert_eq!(
        plan_with(&|at| {
            at.wrote(9, 10_000).see(&path(9), 12_000);
        }),
        (false, 2)
    );
    assert_eq!(
        plan_with(&|at| {
            at.see("Music/theirs.mp3", 90_000);
        }),
        (false, 2)
    );
    // A file no one has looked for is not counted on.
    assert_eq!(
        plan_with(&|at| {
            at.wrote(9, 10_000);
        }),
        (false, 2)
    );
    assert_eq!(
        plan_with(&|at| at.settings.reserve_bytes = Some(5_000)),
        (false, 1)
    );
    // A limit caps it, and never adds to it.
    assert_eq!(
        plan_with(&|at| {
            at.storage.free_bytes = 500_000;
            at.settings.limit_bytes = Some(15_000);
        }),
        (false, 3)
    );
    assert_eq!(
        plan_with(&|at| at.settings.limit_bytes = Some(900_000)),
        (false, 2)
    );
    // What must stay counts against the limit too.
    assert_eq!(
        plan_with(&|at| {
            at.storage.free_bytes = 500_000;
            at.settings.limit_bytes = Some(15_000);
            at.holds(9, 5_000).masters.insert(9, Master::Gone);
        }),
        (false, 2)
    );
    // What is cut and cannot be removed takes from what is left: without it
    // three would fit.
    for (master, added) in [(Master::Here, 3), (Master::Gone, 2)] {
        let mut states = States::new();
        states.storage.free_bytes = 10_000;
        for n in 1..=3 {
            states.want(n, Ok(made(n, 5_000)));
        }
        states.want(4, Ok(made(4, 10_000))).holds(4, 10_000);
        states.masters.insert(4, master);
        let plan = states.plan();
        assert_eq!((plan.fits, plan.counts.add.tracks), (false, added));
    }
    let default = Settings {
        reserve_bytes: None,
        limit_bytes: None,
        when_full: DeviceWhenFull::Ask,
    };
    let of = |total_bytes| {
        default.reserve(&Storage {
            total_bytes,
            free_bytes: 0,
            cluster_bytes: 1,
        })
    };
    assert_eq!(of(1_000_000_000), 256_000_000);
    assert_eq!(of(400_000_000_000), 4_000_000_000);
}

#[test]
fn removes_come_first_then_replaces_that_shrink_then_those_that_grow_then_adds() {
    let mut states = States::new();
    states.want(1, Ok(made(1, 5_000)));
    for (n, bytes) in [(2, 9_000), (3, 1_000)] {
        let mut retagged = made(n, bytes);
        retagged.key = key(n, "Lanterns", Codec::Flac, 1);
        states.want(n, Ok(retagged)).holds(n, 5_000);
    }
    states.holds(4, 5_000);
    states.want(5, Err(Unmade::NoFormat));
    assert_eq!(
        states.told(),
        [
            (Kind::Remove, Reason::NotWanted, 4),
            (Kind::Replace, Reason::Tags, 3),
            (Kind::Replace, Reason::Tags, 2),
            (Kind::Add, Reason::Rule, 1),
            (Kind::Blocked, Reason::NoFormat, 5)
        ]
    );
    let storage = Storage {
        total_bytes: 100_000,
        free_bytes: 10_000,
        cluster_bytes: CLUSTER,
    };
    assert!(!delete_first(&storage, 4_000, 5_500));
    assert!(delete_first(&storage, 4_001, 5_500));
}

#[test]
fn the_figures_say_what_is_estimated_and_what_skipping_retags_saves() {
    let mut states = States::new();
    let mut encoded = made(1, 30_000);
    encoded.size.exact = false;
    encoded.how = DeviceHow::Encode;
    encoded.encode_ms = 400_000;
    let mut cached = made(2, 10_000);
    cached.how = DeviceHow::Encode;
    let mut retagged = made(3, 20_000);
    retagged.key = key(3, "Lanterns", Codec::Flac, 1);
    let mut recovered = made(4, 40_000);
    recovered.key = key(4, "Kites", Codec::Flac, 2);
    states
        .want(1, Ok(encoded))
        .want(2, Ok(cached))
        .want(3, Ok(retagged))
        .want(4, Ok(recovered))
        .holds(3, 25_000)
        .holds(4, 40_000);
    states.speed = Speed {
        write_bps: 10_000,
        encode_rate: 10.0,
    };
    let plan = states.plan();
    assert_eq!(plan.figures.to_copy_bytes, 100_000);
    assert!(!plan.figures.exact);
    assert!((plan.figures.estimated_share - 0.3).abs() < 1e-9);
    // Ten seconds of bytes and four files, or forty of encoding.
    assert_eq!(plan.figures.estimated_ms, 40_000);
    assert_eq!(plan.figures.free_after_bytes, 500_000 - 40_000 + 5_000);
    let skipping = plan.figures_skipping_retags;
    assert_eq!(skipping.to_copy_bytes, 40_000);
    assert_eq!(skipping.free_after_bytes, 460_000);
    assert!((skipping.estimated_share - 0.75).abs() < 1e-9);
    assert_eq!(plan.counts.replace.tags.bytes, 20_000);
    assert_eq!(plan.counts.replace.cover.bytes, 40_000);
    assert_eq!((plan.encodes_needed, plan.encodes_cached), (1, 1));
    assert_eq!(plan.to_do(true).count(), 2);
    let after = plan.room.after.unwrap();
    assert_eq!(after.managed_bytes, 65_000 + 100_000 - 65_000);
    assert_eq!(after.free_bytes, plan.figures.free_after_bytes);
}

#[test]
fn an_unattended_sync_stops_where_many_files_went_or_are_wanted_no_more() {
    let stopped = |managed: i64, gone: i64, unwanted: i64| {
        let mut states = States::new();
        states.storage.free_bytes = u64::MAX / 4;
        for n in 1..=managed {
            // Enough of them to need more IDs than a byte has.
            states.baselines.push(Baseline {
                object: n,
                appearance: n,
                id: Id::from_bytes(u128::try_from(n).unwrap().to_be_bytes()),
                album: None,
                object_key: keyed(&path(n)),
                key: key(n, "Kites", Codec::Flac, 1),
                signature: sig(10, 1),
            });
            if n <= gone {
                states.absent(n);
                continue;
            }
            states.see(&path(n), 10);
            if n > gone + unwanted {
                states.units.push(Unit {
                    rule: SOURCE,
                    tracks: vec![n],
                });
                states.tracks.insert(
                    n,
                    Track {
                        appearance: n,
                        id: Id::from_bytes(u128::try_from(n).unwrap().to_be_bytes()),
                        album: None,
                        names: Names::default(),
                        file: Ok(made(n, 10)),
                    },
                );
            }
        }
        !breakers(&states.plan(), &states.settings).is_empty()
    };
    // Twenty-five go by themselves, out of however few.
    assert!(!stopped(25, 0, 25));
    assert!(stopped(26, 0, 26));
    assert!(stopped(100, 13, 13));
    // Out of many, one in fifty does.
    assert!(!stopped(2_000, 20, 20));
    assert!(stopped(2_000, 20, 21));
}

#[test]
fn a_plan_is_told_by_what_it_does_and_not_by_what_moves_by_itself() {
    let mut states = States::new();
    states.want(1, Ok(made(1, 4_500)));
    let first = states.plan();
    states.storage.free_bytes -= 5;
    let mut better = made(1, 4_600);
    better.size.exact = false;
    states.tracks.get_mut(&1).unwrap().file = Ok(better);
    let second = states.plan();
    assert_eq!(first.fingerprint(), second.fingerprint());
    assert_eq!(first.actions[0].id, second.actions[0].id);
    states.want(2, Ok(made(2, 4_500)));
    let third = states.plan();
    assert_ne!(first.fingerprint(), third.fingerprint());
    assert_eq!(first.actions[0].id, third.actions[0].id);
    let ids: BTreeMap<Id, ()> = third.actions.iter().map(|one| (one.id, ())).collect();
    assert_eq!(ids.len(), 2);
}

#[test]
fn paths_do_not_depend_on_the_order_things_are_claimed_in() {
    let paths = |order: [i64; 2]| {
        let mut states = States::new();
        for n in order {
            states.want(n, Ok(made(n, 10)));
            states.tracks.get_mut(&n).unwrap().names.track = Some(1);
        }
        let mut paths: Vec<_> = states
            .plan()
            .actions
            .into_iter()
            .map(|action| (action.appearance, action_path(&action).unwrap()))
            .collect();
        paths.sort();
        paths
    };
    assert_eq!(paths([1, 2]), paths([2, 1]));
    let [(_, plain), (_, suffixed)] = paths([1, 2]).try_into().unwrap();
    assert_eq!(plain, path(1));
    assert_ne!(suffixed, plain);
}

#[test]
fn persistent_keys_match_by_id_ignore_device_renames_and_allow_duplicate_filenames() {
    let puoid = |n: u128| ObjectKey::Persistent(0x0100_0000 + n);
    let mut states = States::new();
    // Track 1 is already on the device, and the device rewrote its flat filename.
    states.want(1, Ok(made(1, 4_500)));
    states.baselines.push(Baseline {
        object: 101,
        appearance: 1,
        id: id(1),
        album: Some(id(99)),
        object_key: puoid(1),
        key: key(1, "Kites", Codec::Flac, 1),
        signature: sig(4_500, 1),
    });
    states.seen.objects.push(Object {
        key: puoid(1),
        path: "01 - Kites (rewritten).flac".to_owned(),
        bytes: 4_500,
        modified_ms: Some(7),
    });
    // Track 2 & Track 3 are wanted with identical titles/track numbers (duplicate flat filenames),
    // and two unmanaged tracks on the device also share that flat filename (plus one leading `._`).
    for n in [2, 3] {
        states.want(n, Ok(made(n, 4_500)));
        states.tracks.get_mut(&n).unwrap().names.track = Some(1);
    }
    states.seen.objects.push(Object {
        key: puoid(90),
        path: "01 Kites.flac".to_owned(),
        bytes: 3_000,
        modified_ms: Some(7),
    });
    states.seen.objects.push(Object {
        key: puoid(91),
        path: "._01 Kites.flac".to_owned(),
        bytes: 3_000,
        modified_ms: Some(7),
    });
    // Track 4 is a baseline whose tags changed -> must emit Replace with Assigned destination.
    let mut retagged = made(4, 4_600);
    retagged.key = key(4, "Lanterns", Codec::Flac, 1);
    states.want(4, Ok(retagged));
    states.baselines.push(Baseline {
        object: 104,
        appearance: 4,
        id: id(4),
        album: Some(id(99)),
        object_key: puoid(4),
        key: key(4, "Kites", Codec::Flac, 1),
        signature: sig(4_500, 4),
    });
    states.seen.objects.push(Object {
        key: puoid(4),
        path: "04 Kites.flac".to_owned(),
        bytes: 4_500,
        modified_ms: Some(7),
    });
    // Track 5 is an unwanted baseline -> Remove by persistent key.
    states.baselines.push(Baseline {
        object: 105,
        appearance: 5,
        id: id(5),
        album: Some(id(99)),
        object_key: puoid(5),
        key: key(5, "Kites", Codec::Flac, 1),
        signature: sig(4_500, 5),
    });
    states.seen.objects.push(Object {
        key: puoid(5),
        path: "05 Kites.flac".to_owned(),
        bytes: 4_500,
        modified_ms: Some(7),
    });
    // Track 6 is missing from inventory -> reads_needed asks for its persistent key.
    states.baselines.push(Baseline {
        object: 106,
        appearance: 6,
        id: id(6),
        album: Some(id(99)),
        object_key: puoid(6),
        key: key(6, "Kites", Codec::Flac, 1),
        signature: sig(4_500, 6),
    });
    let (ask, sign) = reads_needed(&states.baselines, &states.seen.objects, &BTreeSet::new());
    assert_eq!(ask, [puoid(6)]);
    assert!(sign.is_empty());
    states.seen.asked.insert(puoid(6), None);

    let plan = states.plan_with_kind(ObjectKeyKind::Persistent);
    assert_eq!(
        told(&plan),
        [
            (Kind::Remove, Reason::NotWanted, 5),
            (Kind::Replace, Reason::Tags, 4),
            (Kind::Add, Reason::Rule, 2),
            (Kind::Add, Reason::Rule, 3),
        ]
    );
    // Track 1 had zero churn despite its rewritten filename.
    assert_eq!(
        plan.close,
        [Closing {
            object: 106,
            reason: EndReason::Missing
        }]
    );
    // Unmanaged flat duplicates are both kept and not miscounted as macOS sidecars.
    assert_eq!(plan.unmanaged.len(), 2);
    assert_eq!(plan.sidecars, 0);
    // Remove carries old persistent key; Replace carries old persistent key + Assigned destination.
    assert_eq!(
        plan.actions[0].destination,
        Some(Destination::Key(puoid(5)))
    );
    assert_eq!(plan.actions[0].old, Some((105, puoid(5))));
    assert!(matches!(
        plan.actions[1].destination,
        Some(Destination::Assigned(_))
    ));
    assert_eq!(plan.actions[1].old, Some((104, puoid(4))));
    // Both Adds get Assigned destinations (never PathTaken) and distinct deterministic IDs.
    assert!(matches!(
        plan.actions[2].destination,
        Some(Destination::Assigned(_))
    ));
    assert!(matches!(
        plan.actions[3].destination,
        Some(Destination::Assigned(_))
    ));
    assert_ne!(plan.actions[2].id, plan.actions[3].id);

    // Offline (LastSeen) planning preserves persistent baselines without needing paths.
    let mut offline = States::new();
    offline.want(1, Ok(made(1, 4_500)));
    offline.baselines.push(states.baselines[0].clone());
    offline.seen = Seen::as_recorded(&offline.baselines, Vec::new());
    let offline_plan = offline.plan_with_kind(ObjectKeyKind::Persistent);
    assert!(offline_plan.actions.is_empty());
    assert_eq!(offline_plan.managed, 1);
}

#[test]
fn persistent_key_conflicts_resolve_by_key_and_drop_without_path_taken() {
    let puoid = ObjectKey::Persistent(0xdead_beef);
    let mut states = States::new();
    states.want(1, Ok(made(1, 4_500)));
    states.baselines.push(Baseline {
        object: 101,
        appearance: 1,
        id: id(1),
        album: Some(id(99)),
        object_key: puoid.clone(),
        key: key(1, "Kites", Codec::Flac, 1),
        signature: sig(4_500, 1),
    });
    states.seen.objects.push(Object {
        key: puoid.clone(),
        path: "01 Kites.flac".to_owned(),
        bytes: 9_000,
        modified_ms: Some(7),
    });
    let (ask, sign) = reads_needed(&states.baselines, &states.seen.objects, &BTreeSet::new());
    assert!(ask.is_empty());
    assert_eq!(sign, std::slice::from_ref(&puoid));
    states
        .seen
        .signed
        .insert(puoid.clone(), Some(sig(9_000, 50)));

    let conflict_plan = states.plan_with_kind(ObjectKeyKind::Persistent);
    assert_eq!(
        told(&conflict_plan),
        [(Kind::Conflict, Reason::ChangedOnDevice, 1)]
    );
    let conflict = &conflict_plan.actions[0];
    let choice_for = |choice| Choice {
        action: conflict.id,
        signature: signature_text(&conflict.conflict.as_ref().unwrap().signature.unwrap()),
        choice,
        offered: true,
    };

    // KeepLibrary -> Replace with Assigned destination + old persistent key.
    states.choices = vec![choice_for(DeviceChoice::KeepLibrary)];
    let keep_lib = states.plan_with_kind(ObjectKeyKind::Persistent);
    assert_eq!(
        told(&keep_lib),
        [(Kind::Replace, Reason::ChangedOnDevice, 1)]
    );
    assert_eq!(keep_lib.actions[0].old, Some((101, puoid.clone())));
    assert!(matches!(
        keep_lib.actions[0].destination,
        Some(Destination::Assigned(_))
    ));

    // KeepDevice -> closes baseline as Unmanaged and adds a fresh copy (never PathTaken).
    states.choices = vec![choice_for(DeviceChoice::KeepDevice)];
    let keep_dev = states.plan_with_kind(ObjectKeyKind::Persistent);
    assert_eq!(told(&keep_dev), [(Kind::Add, Reason::Rule, 1)]);
    assert_eq!(
        keep_dev.close,
        [Closing {
            object: 101,
            reason: EndReason::Unmanaged,
        }]
    );
    assert_eq!(keep_dev.unmanaged.len(), 1);
}

#[test]
fn out_of_band_metadata_plans_zero_byte_retag_for_tags_and_cover_and_replace_for_audio() {
    let mut states = States::new();
    let mp3 = |n: i64, title: &str, cover: u8, bytes: u64, encode_ms: u64| Made {
        key: key(n, title, Codec::Mp3, cover),
        codec: Codec::Mp3,
        how: DeviceHow::AsIs,
        size: FileSize { bytes, exact: true },
        encode_ms,
        item: n,
        revision: n,
        from: format(Codec::Mp3),
        to: format(Codec::Mp3),
    };
    // Track 1: tags changed; Track 2: cover changed; Track 3: audio changed; Track 4: new add.
    // Give Track 1 & Track 2 non-zero encode_ms to verify Retag never adds encode_ms.
    states.want(1, Ok(mp3(1, "Kites Updated", 1, 5_000, 5_000)));
    states.want(2, Ok(mp3(2, "Lantern", 2, 5_000, 5_000)));
    states.want(3, Ok(mp3(3, "Harbor", 3, 6_000, 0)));
    states.want(4, Ok(mp3(4, "Signal", 4, 4_000, 0)));

    for (obj, app, title, cover, audio_seed) in [
        (101, 1_i64, "Kites", 1_u8, 1_i64),
        (102, 2_i64, "Lantern", 99_u8, 2_i64),
        (103, 3_i64, "Harbor", 3_u8, 99_i64),
    ] {
        let puoid = ObjectKey::Persistent(obj as u128);
        states.baselines.push(Baseline {
            object: obj,
            appearance: app,
            id: id(app),
            album: Some(id(99)),
            object_key: puoid.clone(),
            key: key(audio_seed, title, Codec::Mp3, cover),
            signature: sig(5_000, app as u8),
        });
        states.seen.objects.push(Object {
            key: puoid,
            path: format!("0{app} {title}.mp3"),
            bytes: 5_000,
            modified_ms: None,
        });
    }

    let plan = states.plan_with_mode(
        ObjectKeyKind::Persistent,
        ritornel_device::MetadataMode::OutOfBand,
    );
    // Sorted: Retag (1, 2) before Replace (3) before Add (4).
    assert_eq!(
        told(&plan),
        [
            (Kind::Retag, Reason::Tags, 1),
            (Kind::Retag, Reason::Cover, 2),
            (Kind::Replace, Reason::Audio, 3),
            (Kind::Add, Reason::Rule, 4),
        ]
    );
    assert_eq!(plan.counts.retag.tracks, 2);
    assert_eq!(plan.counts.retag.bytes, 0);
    assert_eq!(plan.counts.replace.audio.tracks, 1);
    assert_eq!(plan.counts.add.tracks, 1);
    // In-place retags copy 0 bytes and are not skipped by skip_retags.
    assert_eq!(plan.figures.to_copy_bytes, 6_000 + 4_000);
    assert_eq!(plan.figures, plan.figures_skipping_retags);
    assert_eq!(plan.to_do(true).count(), 4);
    // Retag destinations point directly at the existing persistent key.
    assert_eq!(
        plan.actions[0].destination,
        Some(Destination::Key(ObjectKey::Persistent(101)))
    );
    assert_eq!(plan.actions[0].size.bytes, 0);
}
