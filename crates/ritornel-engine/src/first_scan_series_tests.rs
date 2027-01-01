//! Random series of what a person does while a library's first scan shows albums, with
//! scans that are killed and cancelled. Each library ends as one that was shown once, at
//! the end of its scan, and that the same was done to then. See "Scanning and audio
//! hashing" in docs/internals/identity.md.

use std::sync::atomic::AtomicBool;

use ritornel_contract::{
    AlbumRef, DeviceFormat, DeviceHiRes, DeviceKind, DeviceRole, DeviceUnit, FILTER_VERSION,
    Filter, IdentificationOutcome, ListKind, Predicate, Query, SyncRuleSpec,
};

use crate::artwork_choice_tests::hide_cover;
use crate::first_scan_tests::{
    AT_ONCE, Dice, Tree, album, catalog, correct, rig_of, scan, settings, tree,
};
use crate::history_tests::search_invalidation_tests::listen_record;
use crate::identification_tests::by_hand;
use crate::scan_tests::{Rig, scrobble};
use crate::sync::{NewTarget, TargetChanges, TargetIdentity};
use crate::{Clock, Id, JobState, ScanSettings, WriteRequest};

#[derive(Debug, Clone)]
enum Act {
    Star(String),
    /// Chooses that an album shows no cover.
    Hide(String),
    Play(String),
    Rule(String),
    Correct(String),
    /// Chooses what an album is matched to.
    Match(String),
}

const fn request(method: &'static str) -> WriteRequest {
    WriteRequest {
        method,
        command: None,
        client: None,
    }
}

/// The ID of what a file is on, where it is shown.
fn on(rig: &Rig, column: &str, file: &str) -> Option<Id> {
    let sql = format!(
        "SELECT e.public_uuid FROM placement p JOIN entity e ON e.id = p.{column}
         JOIN source_item si ON si.id = p.source_item_id WHERE si.provider_key = ?1"
    );
    let id = rig.library.read(|connection| {
        let mut statement = connection.prepare(&sql)?;
        let ids = statement.query_map([file], |row| row.get::<_, [u8; 16]>(0))?;
        Ok(ids.collect::<Result<Vec<_>, _>>()?)
    });
    id.unwrap().first().copied().map(Id::from_bytes)
}

/// What a person does, and whether they could.
fn act(rig: &Rig, number: u8, act: &Act) -> bool {
    match act {
        Act::Star(file) => on(rig, "recording_id", file).is_some_and(|song| {
            let history = rig.library.history();
            let rated = history.set_rating(request("library.rate"), song, Some(80), |_, _| {
                String::new()
            });
            rated.is_ok()
        }),
        Act::Play(file) => on(rig, "track_id", file).is_some_and(|track| {
            let history = rig.library.history();
            let listener = history.default_listener().unwrap().unwrap();
            let started = 1_750_000_000_000 + i64::from(number) * 1_000_000;
            let (listen, stamps) = listen_record(
                &rig.library,
                number,
                listener,
                track,
                started,
                150_000,
                None,
            );
            history.ingest_listen(&listen, stamps, None).unwrap();
            true
        }),
        Act::Rule(file) => on(rig, "release_group_id", file).is_some_and(|album| {
            let name = format!("Folder {number}");
            let target = rig.library.add_sync_target(
                request("devices.add"),
                NewTarget {
                    kind: DeviceKind::Folder,
                    family: "folder".to_owned(),
                    removable: false,
                    name,
                    format: DeviceFormat::Lossless {
                        hi_res: DeviceHiRes::AsIs,
                    },
                    purpose: None,
                    cover_px: None,
                    layout: "artist_album".to_owned(),
                    music_root: "Music".to_owned(),
                    identity: TargetIdentity {
                        volume: Default::default(),
                        mtp: None,
                        host: Some(rig.library.hub()),
                        root: Some(ritornel_device::Token([number; 16])),
                        relative_path: None,
                    },
                },
            );
            let rule = SyncRuleSpec {
                sync_rule_id: Id::from_bytes([number; 16]).into(),
                role: DeviceRole::InOrder,
                list: ListKind::Albums,
                query: Query {
                    filter: Some(Filter {
                        version: FILTER_VERSION,
                        predicate: Predicate::Albums {
                            albums: vec![AlbumRef::ReleaseGroup { id: album.into() }],
                        },
                    }),
                    ..Query::default()
                },
                unit: DeviceUnit::Albums,
                limit: None,
            };
            let changes = TargetChanges {
                rules: Some(vec![rule]),
                ..TargetChanges::default()
            };
            let target = target.unwrap().result_json.parse().unwrap();
            rig.library
                .change_sync_target(request("devices.update"), target, changes)
                .unwrap();
            true
        }),
        Act::Hide(file) => {
            on(rig, "release_id", file).is_some_and(|release| hide_cover(rig, release))
        }
        Act::Correct(file) => on(rig, "release_group_id", file).is_some_and(|_| {
            correct(rig, file);
            true
        }),
        Act::Match(file) => on(rig, "release_id", file).is_some_and(|release| {
            let edition = format!("edition {number}");
            by_hand::choose(&rig.library, number, release, &edition).is_ok()
        }),
    }
}

/// What was done, by the files it is about now.
fn done(rig: &Rig) -> Vec<String> {
    let files = |column: &str, id: &str| {
        format!(
            "(SELECT group_concat(file, ', ')
              FROM (SELECT si.provider_key AS file FROM placement p
              JOIN source_item si ON si.id = p.source_item_id AND si.item_kind = 'file'
              WHERE p.{column} = coalesce(
                (SELECT successor_id FROM entity_successor WHERE entity_id = {id}), {id})
              ORDER BY 1))"
        )
    };
    let mut all = rig.rows(&format!(
        "SELECT DISTINCT 'star', value, {} FROM listener_rating
         WHERE recording_id IS NOT NULL ORDER BY 3",
        files("recording_id", "listener_rating.recording_id")
    ));
    all.extend(rig.rows(&format!(
        "SELECT 'plays', t.plays, {} FROM track t WHERE t.plays > 0 ORDER BY 3",
        files("track_id", "t.id")
    )));
    all.extend(rig.rows(&format!(
        "SELECT 'heard', h.release_group_id IS NOT NULL, {} FROM play_event p
         JOIN heard_album h ON h.id = p.heard_album_id ORDER BY 3",
        files("release_group_id", "h.release_group_id")
    )));
    let rules = rig.rows("SELECT query_json FROM sync_rule ORDER BY public_uuid");
    for rule in rules {
        let album = rule
            .split('"')
            .find_map(|word| word.split_once('_').filter(|(_, id)| id.len() == 32));
        let (_, id) = album.expect("a rule by an album's ID");
        all.extend(rig.rows(&format!(
            "SELECT 'rule', {} FROM entity e WHERE e.public_uuid = unhex('{id}')",
            files("release_group_id", "e.id")
        )));
    }
    all.extend(matches(rig));
    all.extend(rig.rows(
        "SELECT 'bound', count(current_recording_id) FROM source_item WHERE item_kind <> 'file'",
    ));
    all
}

/// What each album was matched to by a person.
fn matches(rig: &Rig) -> Vec<String> {
    let all = rig.library.identifications(&Default::default(), true);
    let rows = all.unwrap().identifications.into_iter();
    let chosen = rows.filter(|row| row.outcome == IdentificationOutcome::Chosen);
    let mut all: Vec<String> = chosen
        .map(|row| {
            let id = Id::from(row.release_id);
            let files = format!(
                "SELECT min(si.provider_key), count(*) FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 JOIN entity e ON e.id = p.release_id WHERE e.public_uuid = unhex('{id}', '-')"
            );
            format!("match|{}|{:?}", rig.one(&files), row.matched)
        })
        .collect();
    all.sort();
    all
}

/// An ID that a client was given of a file's song or track.
type Held = (&'static str, Id, String);

/// Those that lead to another song or track by now than the file is on.
fn astray<'a>(rig: &Rig, held: &'a [Held]) -> Vec<&'a Held> {
    let leads = |id: &Id| {
        let sql = "SELECT coalesce(n.public_uuid, e.public_uuid) FROM entity e
                   LEFT JOIN entity_successor s ON s.entity_id = e.id
                   LEFT JOIN entity n ON n.id = s.successor_id WHERE e.public_uuid = ?1";
        let now = rig.library.read(|connection| {
            Ok(connection.query_row(sql, [id.as_bytes()], |row| row.get::<_, [u8; 16]>(0))?)
        });
        Some(Id::from_bytes(now.unwrap()))
    };
    held.iter()
        .filter(|(column, id, file)| leads(id) != on(rig, column, file))
        .collect()
}

/// The most files that an album has here.
const LARGEST: usize = 10;

/// Two albums of one name that share songs. Half of the second can be in another folder.
fn hits(dice: &mut Dice, tree: &mut Tree, is_apart: bool) {
    let id = |n: u64| format!("{n}f1c2d4e-5a6b-4c7d-8e9f-00000000000{n}");
    let first: Vec<u16> = (101..=110).collect();
    let (halves, rest) = ([101, 102, 103, 131, 132], [133, 134, 135, 136, 137]);
    let mut places = ["A hits", "Artist 1/Hits", "M hits", "Z hits"];
    for at in (1..places.len()).rev() {
        places.swap(at, dice.below(at as u64 + 1) as usize);
    }
    album(tree, places[0], "Greatest Hits", &id(9), &first);
    album(tree, places[1], "Greatest Hits", &id(1), &halves);
    let other = if is_apart { places[2] } else { places[1] };
    album(tree, other, "Greatest Hits", &id(1), &rest);
}

fn of<'a>(dice: &mut Dice, files: &'a [String]) -> &'a str {
    &files[dice.below(files.len() as u64) as usize]
}

/// A series, its acts, and some of the IDs that were seen meanwhile.
fn series(seed: u64) -> (Tree, bool, Vec<Act>, Rig, Vec<Held>) {
    let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let mut tree = tree(&mut dice);
    let is_apart = dice.below(2) == 0;
    hits(&mut dice, &mut tree, is_apart);
    let files: Vec<String> = tree
        .keys()
        .filter(|file| file.ends_with(".wav"))
        .cloned()
        .collect();
    let mut rig = rig_of(&tree);
    let has_scrobble = dice.below(4) == 0;
    if has_scrobble {
        scrobble(&rig, "Moss Arcade", "Song 105");
    }
    let settings = ScanSettings {
        show_files: 1 + dice.below(20) as usize,
        show_rest: if dice.below(2) == 0 { 0 } else { 30 },
        ..settings(1 + dice.below(24) as usize)
    };
    // What goes by an album's ID, or by all of its files, is chosen of whole albums alone:
    // half of one can be in a folder of its own, or in the next batch.
    let is_whole =
        |file: &str| !is_apart && !file.contains(" home/") && settings.batch_files >= LARGEST;
    let (mut run, mut row) = rig.start(settings);
    let (mut acts, mut is_cancelled, stop) = (Vec::new(), false, AtomicBool::new(false));
    let mut held = Vec::new();
    loop {
        for column in ["recording_id", "track_id"] {
            let file = of(&mut dice, &files);
            held.extend(on(&rig, column, file).map(|id| (column, id, file.to_owned())));
        }
        rig.clock.set(rig.clock.now_ms() + dice.below(3000) as i64);
        run.prepare(&stop, &mut |_| {}).unwrap();
        rig.clock.set(rig.clock.now_ms() + dice.below(3000) as i64);
        let is_done = run.commit(&rig.library).unwrap().is_some();
        let fate = dice.below(36);
        if !is_done && fate < 4 {
            if fate < 2 {
                run.save_progress(&rig.server).unwrap();
            }
            // Killed, and started again as the server does.
            drop(run);
            rig.library.catch_up_catalog_unbounded().unwrap();
            run = rig.take_up(settings);
            continue;
        }
        run.save_progress(&rig.server).unwrap();
        if is_done {
            rig.server
                .finish_job(row, JobState::Succeeded, None)
                .unwrap();
            break;
        }
        if acts.len() < 12 && dice.below(3) == 0 {
            let file = of(&mut dice, &files).to_owned();
            let next = match dice.below(5) {
                0 => Act::Play(file),
                1 => Act::Hide(file),
                2 if is_whole(&file) => Act::Match(file),
                _ => Act::Star(file),
            };
            if act(&rig, acts.len() as u8 + 1, &next) {
                acts.push(next);
            }
        }
        if fate >= 34 && !is_cancelled {
            is_cancelled = true;
            drop(run);
            rig.server
                .finish_job(row, JobState::Canceled, None)
                .unwrap();
            // The server takes what goes by an album's ID again until the next scan.
            let file = of(&mut dice, &files).to_owned();
            let next = match dice.below(2) {
                0 => Act::Rule(file.clone()),
                _ => Act::Correct(file.clone()),
            };
            if is_whole(&file) && act(&rig, acts.len() as u8 + 1, &next) {
                acts.push(next);
            }
            (run, row) = rig.start(settings);
        }
    }
    (tree, has_scrobble, acts, rig, held)
}

#[test]
fn library_ends_as_if_shown_once_whatever_is_done_meanwhile() {
    let (mut wrong, mut all) = (Vec::new(), 0);
    for seed in 1..=40 {
        let (tree, has_scrobble, acts, early, held) = series(seed);
        let lost = astray(&early, &held);
        assert!(lost.is_empty(), "seed {seed}: {lost:?}");
        let mut once = rig_of(&tree);
        if has_scrobble {
            scrobble(&once, "Moss Arcade", "Song 105");
        }
        scan(&mut once, AT_ONCE);
        for (at, next) in acts.iter().enumerate() {
            assert!(act(&once, at as u8 + 1, next), "seed {seed}: {next:?}");
        }
        all += acts.len();
        let of = |rig: &Rig| [catalog(rig), done(rig)].concat();
        let (one, other) = (of(&early), of(&once));
        if one != other {
            let only = |a: &[String], b: &[String]| -> Vec<String> {
                a.iter().filter(|row| !b.contains(row)).cloned().collect()
            };
            wrong.push((seed, acts, only(&one, &other), only(&other, &one)));
        }
    }
    assert!(
        wrong.is_empty(),
        "{:#?}",
        wrong.iter().take(3).collect::<Vec<_>>()
    );
    assert!(all > 150, "{all} acts");
}
