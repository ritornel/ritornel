//! A library's sources, planned and carried out on a folder, with the records
//! a run makes of it.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use ritornel_contract::{
    AlbumRef, DeviceBasis, DeviceFormat, DeviceHiRes, DeviceLossyTarget, Filter, ListKind,
    Predicate, Query, Sort, SortKey, SyncActionKind as Kind, SyncActionReason as Reason,
};
use ritornel_device::{
    Authority, DeviceDriver, DeviceError, DeviceSession, Digest, Expected, InventoryScope, Marker,
    Object, ObjectKey, ObjectKeyKind, ObjectPath, Progress, Put, Replaces, RootMarker, Signature,
    Token, Volume, VolumeIdentity,
};
use ritornel_store::{InvalidationSet, WriteScope};

use crate::list::ListError;
use ritornel_audio::FileFacts;
use ritornel_playback::test_helpers::{ALBUM, Track};

fn catalog(library: &LibraryStore, server: Id, tracks: &[Track]) -> (Vec<Id>, Vec<i64>) {
    ritornel_playback::test_helpers::try_catalog(library, server, tracks).unwrap()
}
use crate::sync::*;
use crate::testing::{CountingEntropy, FixedClock, Scratch};
use crate::{Id, LibraryStore, ServerStore, WriteRequest};

/// 2026-11-15 21:00:00 UTC.
const T0: i64 = 1_794_776_400_000;
const TARGET: Id = Id::from_bytes([0xd1; 16]);
const ROOT: Token = Token([0xe1; 16]);
const PLAYS: &[&str] = &["flac", "mp3"];

/// A library whose album is on disk, and a folder it is synced to.
struct Rig {
    scratch: Scratch,
    clock: Arc<FixedClock>,
    servers: ServerStore,
    library: LibraryStore,
    server: Id,
    appearances: Vec<Id>,
    inventories: u8,
}

fn request() -> WriteRequest {
    WriteRequest {
        method: "test.sync",
        command: None,
        client: None,
    }
}

fn rig() -> Rig {
    let clock = Arc::new(FixedClock::at(T0));
    let entropy = Arc::new(CountingEntropy::default());
    let servers = ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let (server, _) = servers.ensure_identity("desk").unwrap();
    let (library, _) = LibraryStore::create_in_memory(
        &server,
        request(),
        |_| String::new(),
        clock.clone(),
        entropy,
    )
    .unwrap();
    let (appearances, _) = catalog(&library, server.server_id, &ALBUM);
    let rig = Rig {
        scratch: Scratch::new(),
        clock,
        servers,
        library,
        server: server.server_id,
        appearances,
        inventories: 0,
    };
    // As a scan leaves it: whole hashes, the container, and ReplayGain read.
    rig.sql(
        "UPDATE audio_asset SET audio_hash = unhex(hex(audio_hash) || hex(audio_hash));
         DROP TRIGGER IF EXISTS source_item_revision_no_update;
         UPDATE source_item_revision SET container = 'flac';
         INSERT INTO source_item_facts
           (revision_id, extractor_version, claims_json, has_mbid, has_original_date_year,
            rev, gain_read, track_gain_db)
           SELECT id, 0, '[]', 0, 0, rev, 1, -6.5 FROM source_item_revision;",
    );
    for track in &ALBUM {
        let path = rig.master(track.file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, track.title).unwrap();
        rig.scan(track.file);
    }
    fs::create_dir(rig.folder()).unwrap();
    let format = serde_json::to_string(&DeviceFormat::Lossless {
        hi_res: DeviceHiRes::Cd,
    })
    .unwrap();
    rig.sql(&format!(
        "INSERT INTO device
           (id, public_uuid, kind, family, removable, name, setup, format_json, folder_purpose,
            cover_px, id3v1, layout, music_root, reserve_bytes, when_full, on_library_change,
            read_plays, scrobble_plays, created_at_ms, rev)
         VALUES (1, X'{target}', 'folder', 'folder', 0, 'Invented folder', 'ready', '{format}',
                 'plain_copy', 500, 0, 'artist_album', 'Music', 0, 'ask', 'nothing', 0, 0, 1, 1);
         INSERT INTO device_epoch (id, device_id, number, root_uuid, started_at_ms, rev)
         VALUES (1, 1, 1, X'{root}', 1, 1);",
        target = hex(TARGET.as_bytes()),
        root = ROOT.to_hex(),
    ));
    rig
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

struct Going;
impl Progress for Going {
    fn cancelled(&self) -> bool {
        false
    }
    fn written(&self, _: u64) {}
}

/// What a track's file holds, in this test: the key it is told by.
fn bytes_of(made: &Made) -> Vec<u8> {
    made.key.as_bytes().to_vec()
}

fn expected(bytes: &[u8]) -> Expected {
    let digest = Digest(*blake3::hash(bytes).as_bytes());
    Expected {
        signature: Signature {
            bytes: bytes.len() as u64,
            sampled: digest,
        },
        digest,
    }
}

/// One read of the folder: a session, and what it saw.
struct Looked {
    session: Box<dyn DeviceSession>,
    seen: Seen,
    inputs: SyncInputs,
    plan: Plan,
    authority: Authority,
}

impl Rig {
    fn appearance_id(&self, index: usize) -> i64 {
        let public = self.appearances[index];
        self.library
            .read(|connection| {
                Ok(connection.query_row(
                    "SELECT id FROM track WHERE public_uuid = ?1",
                    [public.as_bytes()],
                    |row| row.get(0),
                )?)
            })
            .unwrap()
    }

    fn sql(&self, sql: &str) {
        let sql = sql.to_owned();
        let scoped = request().scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
        self.library
            .write(scoped, move |write| {
                write.connection().execute_batch(&sql)?;
                Ok(String::new())
            })
            .unwrap();
    }

    /// Records a master's length and time, as a scan does.
    fn scan(&self, file: &str) {
        let facts = FileFacts::of(&fs::metadata(self.master(file)).unwrap());
        self.sql(&format!(
            "UPDATE source_item SET size_bytes = {}, mtime_ms = {} WHERE provider_key = '{file}'",
            facts.size_bytes, facts.mtime_ms
        ));
    }

    fn count(&self, sql: &str) -> i64 {
        let sql = sql.to_owned();
        self.library
            .read(move |connection| Ok(connection.query_row(&sql, [], |row| row.get(0))?))
            .unwrap()
    }

    fn master(&self, file: &str) -> PathBuf {
        self.scratch.path().join("library").join(file)
    }

    fn folder(&self) -> PathBuf {
        self.scratch.path().join("folder")
    }

    fn roots(&self) -> HashMap<String, PathBuf> {
        HashMap::from([("music".to_owned(), self.scratch.path().join("library"))])
    }

    /// Puts a rule after those there are.
    fn rule(&self, n: u8, role: &str, unit: &str, list: ListKind, query: Query, limit: &str) {
        let saved = serde_json::to_string(&SavedQuery { list, query }).unwrap();
        self.sql(&format!(
            "INSERT INTO sync_rule
               (public_uuid, device_id, role, position, query_json, unit, row_limit, rev)
             VALUES (X'{}', 1, '{role}', {n}, '{saved}', '{unit}', {limit}, 1)",
            hex(&[n; 16])
        ));
    }

    /// Every song, by record.
    fn want_everything(&self) {
        let query = Query {
            sort: Some(vec![Sort {
                key: SortKey::Album,
            }]),
            ..Query::default()
        };
        self.rule(1, "in_order", "tracks", ListKind::Tracks, query, "NULL");
    }

    fn inputs(&self) -> Result<SyncInputs, ListError> {
        let device = FolderDriver::new(PLAYS.to_vec(), None).description();
        self.library
            .sync_inputs(TARGET, self.server, &self.roots(), &device, |_, _, _| {
                Ok(None)
            })
    }

    /// The tracks wanted, by their place on the album.
    fn wanted(&self) -> Vec<Vec<i64>> {
        self.inputs()
            .unwrap()
            .units
            .into_iter()
            .map(|unit| unit.tracks)
            .collect()
    }

    fn volume(&self) -> Volume {
        Volume {
            root: self.folder(),
            identity: VolumeIdentity::default(),
            filesystem: None,
            removable: false,
            usb: None,
        }
    }

    /// Reads the folder, settles what the last run left and plans.
    fn look(&mut self) -> Looked {
        let driver = FolderDriver::new(PLAYS.to_vec(), None);
        let mut session = driver.open(&self.volume()).unwrap();
        self.inventories += 1;
        let inventory = Token([self.inventories; 16]);
        let scope = InventoryScope {
            inventory,
            music_root: ObjectPath::new("Music"),
        };
        let mut objects: Vec<Object> = Vec::new();
        let mut cursor = None;
        loop {
            let page = session.inventory(&scope, cursor, &|| false).unwrap();
            objects.extend(page.objects);
            cursor = page.next;
            if cursor.is_none() {
                break;
            }
        }
        let found = self
            .library
            .sync_in_doubt(TARGET, ObjectKeyKind::Path)
            .unwrap()
            .into_iter()
            .map(|doubt| {
                let mut read_key = |key: &ObjectKey| match session.whole(key) {
                    Ok(whole) => Some(whole),
                    Err(DeviceError::NotFound) => None,
                    Err(error) => panic!("{error}"),
                };
                DoubtFound {
                    row: doubt.row,
                    new: match &doubt.target {
                        DoubtTarget::Key(key) => read_key(key).map(|whole| (key.clone(), whole)),
                        DoubtTarget::None | DoubtTarget::ByContent { .. } => None,
                    },
                    metadata_unverified: false,
                    old: doubt.old_key.as_ref().and_then(read_key),
                }
            })
            .collect();
        self.library
            .sync_settle(
                TARGET,
                ObjectKeyKind::Path,
                ritornel_device::PlaySource::None,
                found,
            )
            .unwrap();
        let inputs = self.inputs().unwrap();
        let (ask, sign) = reads_needed(&inputs.baselines, &objects, &inputs.doubted);
        let asked = session.stat(&ask).unwrap();
        let seen = Seen {
            objects,
            asked: ask.into_iter().zip(asked).collect(),
            signed: sign
                .into_iter()
                .map(|key| {
                    let sig = session.signature(&key).unwrap();
                    (key, Some(sig))
                })
                .collect(),
        };
        let plan = Plan::of(&Inputs {
            target: TARGET,
            key_kind: ObjectKeyKind::Path,
            metadata_mode: ritornel_device::MetadataMode::Embedded,
            naming: Naming {
                music_root: inputs
                    .settings
                    .music_root
                    .as_ref()
                    .map_or("", ObjectPath::as_str),
                prefix_bytes: 0,
                max_bytes: 250,
            },
            units: &inputs.units,
            tracks: &inputs.tracks,
            baselines: &inputs.baselines,
            seen: &seen,
            basis: DeviceBasis::Live,
            storage: session.storage().unwrap(),
            settings: inputs.settings.room,
            choices: &[],
            speed: Speed {
                write_bps: 25_000_000,
                encode_rate: 100.0,
            },
            master: &|appearance| inputs.master(appearance),
        });
        Looked {
            session,
            seen,
            inputs,
            plan,
            authority: Authority {
                inventory,
                root: ROOT,
                epoch: 1,
                reserve_bytes: 0,
            },
        }
    }

    /// A run of the plan, whose every action was issued and of which `done`
    /// were carried out before it was cut off, with nothing recorded.
    fn cut_off(&mut self, run: i64, looked: &mut Looked, done: usize) {
        self.sql(&format!(
            "INSERT INTO sync_run
               (id, public_uuid, device_id, command_uuid, job_uuid, host_server_id, epoch_id,
                plan_revision, library_revision, begin_again, accept_cut, skip_retags, outcome,
                opened_at_ms, ended_at_ms, rev)
             VALUES ({run}, X'{}', 1, randomblob(16), randomblob(16),
                     (SELECT min(id) FROM server), 1, 1, 1, 0, 0, 0, 'cut_off', 1, 2, 1)",
            hex(&[u8::try_from(run).unwrap(); 16])
        ));
        let marker = RootMarker {
            target: Token(*TARGET.as_bytes()),
            root: ROOT,
            epoch: 1,
            run: None,
        };
        if looked.session.read_marker(Marker::Root).unwrap().is_none() {
            looked
                .session
                .write_marker(&looked.authority, Marker::Root, &marker.to_text())
                .unwrap();
        }
        let actions: Vec<Action> = looked.plan.to_do(false).cloned().collect();
        for (at, action) in actions.iter().enumerate() {
            self.issue(run, at, action);
            if at < done {
                carry_out(looked, action);
            }
        }
        self.library
            .sync_close(TARGET, looked.plan.close.clone())
            .unwrap();
    }

    /// Writes an action down as issued.
    fn issue(&self, run: i64, at: usize, action: &Action) {
        let new = action
            .file
            .as_ref()
            .filter(|_| action.kind != Kind::Remove)
            .map(|file| expected(&bytes_of(file)));
        let written = action.file.as_ref().filter(|_| action.kind != Kind::Remove);
        let kind = match action.kind {
            Kind::Add => "add",
            Kind::Replace => "replace",
            _ => "remove",
        };
        let blob = |digest: Option<Digest>| {
            digest.map_or("NULL".to_owned(), |digest| format!("X'{digest:?}'"))
        };
        let number = |n: Option<u64>| n.map_or("NULL".to_owned(), |n| n.to_string());
        self.sql(&format!(
            "INSERT INTO sync_action
               (public_uuid, run_id, device_id, ordinal, kind, reason, track_id, source_item_id,
                source_revision_id, object_id, object_key, projection_key, expect_old_bytes, expect_old_sampled,
                expect_new_bytes, expect_new_hash, expect_new_sampled, bytes, state,
                detail_json, issued_at_ms, rev)
             VALUES (randomblob(16), {run}, 1, {at}, '{kind}', 'source', {appearance}, {item}, {revision},
                     {object},
                     '{path}', {key}, {old}, {old_sampled}, {new}, {new_hash}, {new_sampled}, 1,
                     'issued', '{{}}', {issued}, 1)",
            appearance = action.appearance.unwrap(),
            object = action
                .old
                .as_ref()
                .map_or("NULL".to_owned(), |(object, _)| object.to_string()),
            path = action
                .destination
                .as_ref()
                .and_then(Destination::key)
                .unwrap()
                .to_storage(),
            key = action
                .file
                .as_ref()
                .map_or("NULL".to_owned(), |file| format!(
                    "X'{}'",
                    hex(file.key.as_bytes())
                )),
            old = number(action.expect_old.map(|old| old.bytes)),
            old_sampled = blob(action.expect_old.map(|old| old.sampled)),
            new = number(new.map(|new| new.signature.bytes)),
            new_hash = blob(new.map(|new| new.digest)),
            new_sampled = blob(new.map(|new| new.signature.sampled)),
            item = written.map_or("NULL".to_owned(), |file| file.item.to_string()),
            revision = written.map_or("NULL".to_owned(), |file| file.revision.to_string()),
            issued = T0 - 5,
        ));
    }

    fn told(&mut self) -> Vec<(Kind, Reason)> {
        self.look()
            .plan
            .actions
            .iter()
            .map(|action| (action.kind, action.reason.clone()))
            .collect()
    }
}

fn action_path(action: &Action) -> String {
    action
        .destination
        .as_ref()
        .and_then(Destination::upload_path)
        .unwrap()
        .as_str()
        .to_owned()
}

fn carry_out(looked: &mut Looked, action: &Action) {
    let Looked {
        session, authority, ..
    } = looked;
    let old = action.old.as_ref().map(|(_, key)| key);
    if action.kind == Kind::Remove {
        session
            .delete(authority, old.unwrap(), action.expect_old.unwrap())
            .unwrap();
        return;
    }
    let bytes = bytes_of(action.file.as_ref().unwrap());
    let path = action
        .destination
        .as_ref()
        .and_then(Destination::upload_path)
        .unwrap();
    session
        .put(
            authority,
            Put {
                path,
                expected: expected(&bytes),
                replaces: old.map(|key| Replaces {
                    key,
                    signature: action.expect_old.unwrap(),
                    delete_first: false,
                }),
                metadata: None,
                reader: &mut &bytes[..],
            },
            &Going,
        )
        .unwrap();
}

#[test]
fn a_run_cut_off_is_settled_by_what_the_device_shows_and_the_next_plan_does_the_rest() {
    let mut at = rig();
    at.want_everything();
    let mut first = at.look();
    let paths: Vec<_> = first.plan.actions.iter().map(action_path).collect();
    assert_eq!(
        paths,
        [
            "Music/Moss Arcade/Tin Weather/01 Paper Kites.flac",
            "Music/Moss Arcade/Tin Weather/02 Lanternfish.flac",
            "Music/Moss Arcade/Tin Weather/03 Interlude.flac",
            "Music/Moss Arcade/Tin Weather/04 Salt Road.flac",
        ]
    );
    at.cut_off(1, &mut first, 2);
    assert_eq!(at.count("SELECT count(*) FROM device_object"), 0);
    // Two files match what was meant, and the plan has the other two.
    let mut second = at.look();
    assert_eq!(second.plan.counts.add.tracks, 2);
    assert_eq!(second.plan.managed, 2);
    assert_eq!(
        at.count("SELECT count(*) FROM device_object WHERE written_at_ms = 1794776399995"),
        2,
        "as of when they were asked for: a play since is of that file"
    );
    assert_eq!(
        at.count(
            "SELECT count(*) FROM sync_action WHERE state = 'skipped' AND error_code = 'cut_off'"
        ),
        2
    );
    assert_eq!(at.count("SELECT actions_done FROM sync_run"), 2);
    assert!(
        at.library
            .sync_in_doubt(TARGET, ObjectKeyKind::Path)
            .unwrap()
            .is_empty()
    );
    at.cut_off(2, &mut second, 2);
    let third = at.look();
    assert!(third.plan.actions.is_empty(), "{:?}", third.plan.actions);
    assert!(third.plan.close.is_empty());
    assert_eq!(third.inputs.baselines_for(MarkerState::Current).len(), 4);
    for begins_again in [MarkerState::EpochEnded, MarkerState::RecordBehind] {
        assert!(third.inputs.baselines_for(begins_again).is_empty());
    }
    assert!(third.seen.objects.len() == 4 && third.plan.unmanaged.is_empty());
    // The artist was corrected: each is replaced for its tags, where it is.
    at.sql("UPDATE artist_credit SET display_text = 'The Moss Arcade'");
    let mut retag = at.look();
    assert_eq!(retag.plan.counts.replace.tags.tracks, 4);
    let kept: Vec<_> = retag.plan.actions.iter().map(action_path).collect();
    assert_eq!(kept, paths);
    at.cut_off(3, &mut retag, 4);
    assert!(at.told().is_empty());
    assert_eq!(
        at.count("SELECT count(*) FROM device_object WHERE end_reason = 'replaced'"),
        4
    );
}

#[test]
fn a_replacement_recovered_takes_over_at_one_moment() {
    let mut at = rig();
    at.want_everything();
    let mut first = at.look();
    at.cut_off(1, &mut first, 4);
    at.look();
    at.sql("UPDATE artist_credit SET display_text = 'The Moss Arcade'");
    // The files were written long before they were asked to be replaced.
    at.sql("DROP TRIGGER device_object_ends_once; UPDATE device_object SET written_at_ms = 5");
    let mut retag = at.look();
    at.cut_off(2, &mut retag, 4);
    // Found an hour later, each took over when it was asked for.
    at.clock.set(T0 + 3_600_000);
    at.look();
    assert_eq!(
        at.count(&format!(
            "SELECT count(*) FROM device_object old
             JOIN device_object new ON new.object_key = old.object_key
              AND new.written_at_ms = old.ended_at_ms
             WHERE old.end_reason = 'replaced' AND new.ended_at_ms IS NULL
               AND old.ended_at_ms = {}",
            T0 - 5
        )),
        4
    );
    // One written after it was asked for, by a clock set back, never ends
    // before it began, and the next begins there.
    at.sql("UPDATE artist_credit SET display_text = 'Moss Arcades'");
    at.sql(&format!(
        "UPDATE device_object SET written_at_ms = {} WHERE ended_at_ms IS NULL",
        T0 + 9
    ));
    let mut again = at.look();
    at.cut_off(3, &mut again, 4);
    at.look();
    assert_eq!(
        at.count(&format!(
            "SELECT count(*) FROM device_object WHERE ended_at_ms = {0} AND written_at_ms = {0}",
            T0 + 9
        )),
        4
    );
    assert_eq!(
        at.count(&format!(
            "SELECT count(*) FROM device_object WHERE ended_at_ms IS NULL AND written_at_ms = {}",
            T0 + 9
        )),
        4
    );
}

#[test]
fn a_replace_by_another_format_cut_short_between_its_two_files_leaves_the_new_one() {
    let mut at = rig();
    at.want_everything();
    let mut first = at.look();
    at.cut_off(1, &mut first, 4);
    at.look();
    let format = serde_json::to_string(&DeviceFormat::Encode {
        target: DeviceLossyTarget::Mp3 {
            mode: ritornel_contract::transcode::Mp3::V0,
        },
    })
    .unwrap();
    at.sql(&format!("UPDATE device SET format_json = '{format}'"));
    let mut encoded = at.look();
    assert_eq!(encoded.plan.counts.replace.format.tracks, 4);
    let mut action = encoded.plan.actions[0].clone();
    let (flac, mp3) = (
        action.old.as_ref().unwrap().1.to_storage(),
        action_path(&action),
    );
    assert!(flac.ends_with(".flac") && mp3.ends_with(".mp3"));
    at.cut_off(2, &mut encoded, 0);
    // The new file was published, and the old one was not yet deleted.
    action.old = None;
    carry_out(&mut encoded, &action);
    let after = at.look();
    let of_first: Vec<_> = after
        .plan
        .actions
        .iter()
        .filter(|one| one.appearance == action.appearance)
        .map(|one| (one.kind, action_path(one)))
        .collect();
    assert_eq!(of_first, [(Kind::Remove, flac.clone())]);
    assert_eq!(after.plan.counts.replace.format.tracks, 3);
    let mut after = after;
    at.cut_off(3, &mut after, 4);
    assert!(at.told().is_empty());
    assert!(!at.folder().join(flac).exists());
    assert!(at.folder().join(mp3).exists());
}

#[test]
fn an_action_in_doubt_is_done_only_if_all_of_its_file_is_there() {
    let mut at = rig();
    at.want_everything();
    let mut first = at.look();
    at.cut_off(1, &mut first, 0);
    let doubts = at
        .library
        .sync_in_doubt(TARGET, ObjectKeyKind::Path)
        .unwrap();
    // Each path holds a file whose length and ends are the ones meant.
    let found: Vec<DoubtFound> = doubts
        .iter()
        .zip(&first.plan.actions)
        .map(|(doubt, action)| {
            let meant = expected(&bytes_of(action.file.as_ref().unwrap()));
            let other = Expected {
                digest: Digest([9; 32]),
                ..meant
            };
            let DoubtTarget::Key(key) = &doubt.target else {
                panic!("expected known path key, got {:?}", doubt.target);
            };
            DoubtFound {
                row: doubt.row,
                new: Some((key.clone(), other)),
                metadata_unverified: false,
                old: None,
            }
        })
        .collect();
    let settled = at
        .library
        .sync_settle(
            TARGET,
            ObjectKeyKind::Path,
            ritornel_device::PlaySource::None,
            found,
        )
        .unwrap();
    assert_eq!((settled.done, settled.conflicts), (0, 4));
    assert_eq!(at.count("SELECT count(*) FROM device_object"), 0);
}

#[test]
fn what_is_in_doubt_and_is_neither_side_is_a_conflict_and_is_signed_before_the_next_plan() {
    let mut at = rig();
    at.want_everything();
    let mut first = at.look();
    at.cut_off(1, &mut first, 4);
    at.look();
    at.sql("UPDATE track SET display_title = display_title || ' II'");
    let mut retag = at.look();
    assert_eq!(retag.plan.counts.replace.tags.tracks, 4);
    at.cut_off(2, &mut retag, 1);
    // One of those not done is gone, and one is something else now, as long
    // as what was there.
    let folder = at.folder();
    let path = |n: usize| folder.join(action_path(&retag.plan.actions[n]));
    fs::remove_file(path(1)).unwrap();
    fs::write(path(2), [b'x'; 32]).unwrap();
    let mut settled = at.look();
    assert_eq!(
        at.count("SELECT count(*) FROM sync_action WHERE state = 'conflict'"),
        1
    );
    let told: Vec<_> = settled
        .plan
        .actions
        .iter()
        .map(|action| (action.kind, action.reason.clone()))
        .collect();
    assert_eq!(
        told,
        [
            (Kind::Replace, Reason::Tags),
            (Kind::Add, Reason::Rule),
            (Kind::Conflict, Reason::ChangedOnDevice),
        ]
    );
    assert_eq!(settled.inputs.doubted.len(), 1);
    assert_eq!(fs::read(path(2)).unwrap(), [b'x'; 32]);
    // Every path in doubt must have been looked at.
    at.cut_off(3, &mut settled, 0);
    let missing = at.library.sync_settle(
        TARGET,
        ObjectKeyKind::Path,
        ritornel_device::PlaySource::None,
        Vec::new(),
    );
    assert!(missing.is_err());
}

#[test]
fn a_file_put_where_an_artists_folder_was_is_in_the_way_and_stops_no_plan() {
    let mut at = rig();
    at.want_everything();
    let mut first = at.look();
    at.cut_off(1, &mut first, 4);
    at.look();
    let artist = at.folder().join("Music/Moss Arcade");
    fs::remove_dir_all(&artist).unwrap();
    fs::write(&artist, b"theirs").unwrap();
    let blocked = at.look();
    assert!(blocked.seen.asked.is_empty());
    assert_eq!(
        blocked
            .plan
            .actions
            .iter()
            .map(|action| (action.kind, action.reason.clone()))
            .collect::<Vec<_>>(),
        vec![(Kind::Blocked, Reason::PathTaken); 4]
    );
    assert_eq!(blocked.plan.close.len(), 4);
    assert_eq!(blocked.plan.unmanaged.len(), 1);
    // Nor where the whole of the music root is one.
    drop(blocked);
    let music = at.folder().join("Music");
    fs::remove_dir_all(&music).unwrap();
    fs::write(&music, b"theirs").unwrap();
    let mut blocked = at.look();
    assert_eq!(
        blocked
            .plan
            .actions
            .iter()
            .map(|action| (action.kind, action.reason.clone()))
            .collect::<Vec<_>>(),
        vec![(Kind::Blocked, Reason::PathTaken); 4]
    );
    assert_eq!(blocked.plan.unmanaged[0].path, "Music");
    // Asked for by name all the same, they are not there.
    let keys: Vec<ObjectKey> = blocked
        .inputs
        .baselines
        .iter()
        .map(|one| one.object_key.clone())
        .collect();
    assert_eq!(blocked.session.stat(&keys).unwrap(), [const { None }; 4]);
    assert_eq!(fs::read(&music).unwrap(), b"theirs");
}

#[test]
fn a_crash_at_the_finish_is_a_complete_run_and_a_library_put_back_is_behind() {
    let mut at = rig();
    at.want_everything();
    let mut first = at.look();
    at.cut_off(7, &mut first, 4);
    let marker = RootMarker {
        target: Token(*TARGET.as_bytes()),
        root: ROOT,
        epoch: 1,
        run: Some(Token([7; 16])),
    };
    let text = marker.to_text();
    let state = || at.library.sync_marker(TARGET, Some(&text)).unwrap();
    // It finished, and the library holds neither its end nor its marker.
    assert_eq!(state(), MarkerState::RecordBehind);
    // A sync of it now has to begin again, and then knows none of its files.
    assert_eq!(check_adopt(false, true, state()), Err(BadAdopt::Required));
    at.sql(&format!("UPDATE sync_run SET expected_marker = '{text}'"));
    assert_eq!(state(), MarkerState::Finished(Token([7; 16])));
    assert_eq!(
        at.count("SELECT count(*) FROM sync_run WHERE outcome = 'complete'"),
        1
    );
    assert_eq!(state(), MarkerState::Current);
    assert_eq!(check_adopt(true, true, state()), Err(BadAdopt::Refused));
    assert_eq!(
        at.library.sync_marker(TARGET, None).unwrap(),
        MarkerState::EpochEnded
    );
    // A run of another storage says nothing of this one.
    at.sql("UPDATE device_epoch SET ended_at_ms = 5");
    assert_eq!(state(), MarkerState::RecordBehind);
    let gone: Vec<DoubtFound> = at
        .library
        .sync_in_doubt(TARGET, ObjectKeyKind::Path)
        .unwrap()
        .into_iter()
        .map(|doubt| DoubtFound {
            row: doubt.row,
            new: None,
            metadata_unverified: false,
            old: None,
        })
        .collect();
    let settled = at
        .library
        .sync_settle(
            TARGET,
            ObjectKeyKind::Path,
            ritornel_device::PlaySource::None,
            gone,
        )
        .unwrap();
    assert_eq!((settled.done, settled.not_done), (0, 4));
    assert_eq!(at.count("SELECT count(*) FROM device_object"), 0);
}

#[test]
fn a_run_some_of_which_failed_is_never_made_complete() {
    let mut at = rig();
    at.want_everything();
    let mut first = at.look();
    at.cut_off(7, &mut first, 4);
    at.look();
    let text = RootMarker {
        target: Token(*TARGET.as_bytes()),
        root: ROOT,
        epoch: 1,
        run: Some(Token([7; 16])),
    }
    .to_text();
    let state = || at.library.sync_marker(TARGET, Some(&text)).unwrap();
    let outcome = |outcome: &str| {
        at.count(&format!(
            "SELECT count(*) FROM sync_run WHERE outcome = '{outcome}'"
        ))
    };
    let crashed = |failed: &str| {
        at.sql(&format!(
            "UPDATE sync_run SET outcome = 'cut_off', expected_marker = '{text}',
                    actions_failed = 0;
             UPDATE sync_action SET state = 'done';
             {failed}"
        ));
    };
    // One that ended so has finished, and what its marker would be is no
    // reason to say more of it.
    crashed("UPDATE sync_run SET outcome = 'failed_in_part'");
    assert_eq!(state(), MarkerState::Current);
    assert_eq!(outcome("failed_in_part"), 1);
    // One that crashed as it finished ends as what came of its actions says.
    for failed in [
        "UPDATE sync_action SET state = 'failed' WHERE ordinal = 2",
        "UPDATE sync_action SET state = 'conflict' WHERE ordinal = 2",
        "UPDATE sync_run SET actions_failed = 1",
    ] {
        crashed(failed);
        assert_eq!(state(), MarkerState::Finished(Token([7; 16])), "{failed}");
        assert_eq!(outcome("failed_in_part"), 1, "{failed}");
        assert_eq!(state(), MarkerState::Current);
    }
    // A conflict that the plan had, and that no one was asked to act on, is
    // no failure of the run.
    crashed("UPDATE sync_action SET state = 'conflict', kind = 'conflict' WHERE ordinal = 2");
    assert_eq!(state(), MarkerState::Finished(Token([7; 16])));
    assert_eq!(outcome("complete"), 1);
    crashed("");
    assert_eq!(state(), MarkerState::Finished(Token([7; 16])));
    assert_eq!(outcome("complete"), 1);
}

#[test]
fn a_file_is_removed_only_if_its_master_is_on_disk_at_that_moment() {
    let mut at = rig();
    at.want_everything();
    let mut first = at.look();
    at.cut_off(1, &mut first, 4);
    at.look();
    at.sql("DELETE FROM sync_rule");
    assert_eq!(at.told(), vec![(Kind::Remove, Reason::NotWanted); 4]);
    let master = |at: &Rig, n: usize| {
        at.library
            .sync_master(at.appearances[n], at.server, &at.roots())
            .unwrap()
    };
    assert_eq!(master(&at, 0), Master::Here);
    // One was cut short, or written over at its length, since it was scanned:
    // it is not the last copy's equal until a scan has read it.
    let first = at.master(ALBUM[0].file);
    let whole = fs::read(&first).unwrap();
    let scanned = fs::metadata(&first).unwrap().modified().unwrap();
    let touch = |at| {
        fs::File::options()
            .write(true)
            .open(&first)
            .unwrap()
            .set_modified(at)
            .unwrap()
    };
    fs::write(&first, &whole[..4]).unwrap();
    touch(scanned);
    assert_eq!(master(&at, 0), Master::Unreachable);
    fs::write(&first, vec![b'x'; whole.len()]).unwrap();
    touch(scanned + std::time::Duration::from_secs(60));
    assert_eq!(master(&at, 0), Master::Unreachable);
    assert_eq!(
        at.told()
            .into_iter()
            .filter(|told| *told == (Kind::Blocked, Reason::MasterUnavailable))
            .count(),
        1
    );
    at.scan(ALBUM[0].file);
    assert_eq!(master(&at, 0), Master::Here);
    // One goes, while its folder stays and no scan has run.
    fs::remove_file(at.master(ALBUM[0].file)).unwrap();
    assert_eq!(master(&at, 0), Master::Gone);
    assert_eq!(
        at.told(),
        [
            (Kind::Remove, Reason::NotWanted),
            (Kind::Remove, Reason::NotWanted),
            (Kind::Remove, Reason::NotWanted),
            (Kind::Conflict, Reason::MasterGone)
        ]
    );
    // The library's folder is away altogether.
    let away = at.scratch.path().join("away");
    fs::rename(at.scratch.path().join("library"), &away).unwrap();
    assert_eq!(master(&at, 1), Master::Unreachable);
    assert_eq!(
        at.told(),
        vec![(Kind::Blocked, Reason::MasterUnavailable); 4]
    );
    let unknown = at
        .library
        .sync_master(at.appearances[1], at.server, &HashMap::new())
        .unwrap();
    assert_eq!(unknown, Master::Unreachable);
    fs::rename(&away, at.scratch.path().join("library")).unwrap();
    // A library emptied by mistake empties no player.
    at.sql(
        "UPDATE source_item SET retired_at_ms = 5 WHERE id > 0;
         DELETE FROM placement;",
    );
    assert_eq!(at.told(), vec![(Kind::Conflict, Reason::MasterGone); 4]);
}

#[test]
fn file_that_no_scan_could_read_is_no_master() {
    let mut at = rig();
    at.want_everything();
    let mut first = at.look();
    at.cut_off(1, &mut first, 4);
    at.look();
    at.sql("DELETE FROM sync_rule");
    // It was damaged since, and a scan has recorded its length and time as
    // they are now, with no audio.
    let file = ALBUM[0].file;
    fs::write(at.master(file), b"no audio").unwrap();
    at.scan(file);
    at.sql(&format!(
        "INSERT INTO source_item_revision
           (source_item_id, revision_number, payload_hash, payload_zstd, observed_at_ms, rev)
         SELECT id, 2, randomblob(32), x'00', 0, 1 FROM source_item WHERE provider_key = '{file}';
         UPDATE source_item SET current_revision_id =
           (SELECT max(id) FROM source_item_revision WHERE source_item_id = source_item.id)
         WHERE provider_key = '{file}'"
    ));
    let master = at
        .library
        .sync_master(at.appearances[0], at.server, &at.roots());
    assert_eq!(master.unwrap(), Master::Gone);
    // As the plan has it.
    let told = at.told();
    let conflicts = told.iter().filter(|(kind, _)| *kind == Kind::Conflict);
    assert_eq!((conflicts.count(), told.len()), (1, 4));
}

#[test]
fn sources_are_asked_afresh_in_their_order_and_take_so_many() {
    let at = rig();
    let by = |key| Query {
        sort: Some(vec![Sort { key }]),
        ..Query::default()
    };
    let only = |predicate| Query {
        filter: Some(Filter {
            version: 1,
            predicate,
        }),
        ..by(SortKey::Album)
    };
    assert!(at.wanted().is_empty());
    let tracks = |ids: &[usize]| Predicate::Tracks {
        track_ids: ids.iter().map(|n| at.appearances[*n].into()).collect(),
    };
    let a = [
        at.appearance_id(0),
        at.appearance_id(1),
        at.appearance_id(2),
        at.appearance_id(3),
    ];
    at.rule(
        1,
        "in_order",
        "tracks",
        ListKind::Tracks,
        by(SortKey::Album),
        "2",
    );
    assert_eq!(at.wanted(), [[a[0]], [a[1]]]);
    at.rule(
        2,
        "always",
        "tracks",
        ListKind::Tracks,
        only(tracks(&[3])),
        "NULL",
    );
    at.rule(
        3,
        "exclude",
        "tracks",
        ListKind::Tracks,
        only(tracks(&[1])),
        "NULL",
    );
    assert_eq!(at.wanted(), [[a[3]], [a[0]]]);
    // A whole album, taken from by the rule that excludes one.
    at.sql("DELETE FROM sync_rule WHERE role <> 'exclude'");
    at.rule(
        1,
        "in_order",
        "albums",
        ListKind::Albums,
        by(SortKey::Artist),
        "1",
    );
    assert_eq!(at.wanted(), [[a[0], a[2], a[3]]]);
    // What its filter names now, not when it was saved.
    at.sql("DELETE FROM sync_rule");
    let rated = only(Predicate::RatedAtLeast { rating: 60 });
    at.rule(1, "in_order", "tracks", ListKind::Tracks, rated, "NULL");
    assert!(at.wanted().is_empty());
    // An album the library no longer has names nothing.
    at.sql("DELETE FROM sync_rule");
    let albums = Predicate::Albums {
        albums: vec![AlbumRef::Release {
            id: (Id::from_bytes([9; 16])).into(),
        }],
    };
    at.rule(
        1,
        "in_order",
        "albums",
        ListKind::Albums,
        only_albums(albums),
        "NULL",
    );
    assert!(at.wanted().is_empty());
    // A list no device is synced from, or a filter of a later version.
    at.sql("DELETE FROM sync_rule");
    at.rule(
        1,
        "in_order",
        "tracks",
        ListKind::Artists,
        Query::default(),
        "NULL",
    );
    assert!(matches!(at.inputs(), Err(ListError::Invalid(_))));
    at.sql("DELETE FROM sync_rule");
    let later = Query {
        filter: Some(Filter {
            version: 99,
            predicate: tracks(&[1]),
        }),
        ..Query::default()
    };
    at.rule(1, "in_order", "tracks", ListKind::Tracks, later, "NULL");
    assert!(matches!(at.inputs(), Err(ListError::Unsupported(_))));
}

#[test]
fn plan_reads_only_what_is_wanted_or_recorded() {
    let mut at = rig();
    let song = |at: &Rig, n: usize| Query {
        filter: Some(Filter {
            version: 1,
            predicate: Predicate::Tracks {
                track_ids: vec![at.appearances[n].into()],
            },
        }),
        ..Query::default()
    };
    at.rule(
        1,
        "in_order",
        "tracks",
        ListKind::Tracks,
        song(&at, 0),
        "NULL",
    );
    let mut first = at.look();
    at.cut_off(1, &mut first, 1);
    at.look();
    at.sql("DELETE FROM sync_rule");
    at.rule(
        1,
        "in_order",
        "tracks",
        ListKind::Tracks,
        song(&at, 1),
        "NULL",
    );
    // A plan that reads a copy of any other song fails on it.
    at.sql(&format!(
        "UPDATE audio_asset SET audio_hash = substr(audio_hash, 1, 16) WHERE id IN (
           SELECT sr.audio_asset_id FROM source_item_revision sr
           JOIN source_item si ON si.id = sr.source_item_id
           WHERE si.provider_key IN ('{}', '{}'))",
        ALBUM[2].file, ALBUM[3].file
    ));
    assert_eq!(
        at.told(),
        [(Kind::Remove, Reason::NotWanted), (Kind::Add, Reason::Rule)]
    );
}

/// What was merged into another keeps its rows, which name it still.
#[test]
fn merged_song_and_album_are_planned_as_what_they_became() {
    let mut at = rig();
    let a = [0, 1, 2, 3].map(|n| at.appearance_id(n));
    let release = at.count("SELECT min(release_id) FROM track");
    // Two of the songs are on a release that became the album's.
    at.sql(&format!(
        "INSERT INTO entity (id, kind, public_uuid, rev) VALUES (900, 'release', randomblob(16), 1);
         INSERT INTO release (id, public_uuid, release_group_id, rev)
         SELECT 900, e.public_uuid, r.release_group_id, 1
         FROM entity e, release r WHERE e.id = 900 AND r.id = {release};
         INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
         VALUES (900, 'release', {release}, 1);
         UPDATE track SET release_id = 900 WHERE id IN ({}, {});",
        a[2], a[3]
    ));
    let albums = Query::default();
    at.rule(1, "in_order", "albums", ListKind::Albums, albums, "1");
    assert_eq!(at.wanted(), [a]);
    let tracks_of = |at: &Rig| at.library.sync_labels(&a[..1]).unwrap()[&a[0]].album_tracks;
    assert_eq!(tracks_of(&at), Some(4));
    let mut first = at.look();
    at.cut_off(1, &mut first, 4);
    at.look();
    // The first song's own file is gone, and the last, whose file is there,
    // became the first.
    at.sql(&format!(
        "UPDATE source_item SET retired_at_ms = 5 WHERE provider_key = '{}';
         INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
         VALUES ({}, 'track', {}, 1);
         UPDATE track SET filed_title = NULL, listed = 0 WHERE id = {};",
        ALBUM[0].file, a[3], a[0], a[3]
    ));
    assert_eq!(at.wanted(), [a[..3].to_vec()]);
    assert_eq!(tracks_of(&at), Some(3));
    let (master, ..) = at.inputs().unwrap().recipe(a[0]).unwrap();
    assert_eq!(master.path, at.master(ALBUM[3].file));
    at.sql("DELETE FROM sync_rule");
    assert_eq!(at.told(), vec![(Kind::Remove, Reason::NotWanted); 4]);
}

#[test]
fn fetched_cover_changes_no_plan() {
    let mut rig = rig();
    rig.want_everything();
    let planned = |rig: &mut Rig| {
        let Looked { plan, inputs, .. } = rig.look();
        let tracks: std::collections::BTreeMap<_, _> = inputs.tracks.iter().collect();
        format!("{:?} {tracks:?}", plan.actions)
    };
    let before = planned(&mut rig);
    rig.sql(
        "INSERT INTO image (id, public_uuid, content_hash, mime_type, size_bytes, rev)
         VALUES (900, randomblob(16), randomblob(32), 'image/png', 1, 1);
         INSERT INTO artwork_display
           (subject_kind, subject_key, entity_id, image_id, source, reference, edition_unsure,
            shown_at_ms, rev)
         SELECT 'album_cover', id, id, 900, 'invented', 'a', 0, 1, 1 FROM release;",
    );
    assert_eq!(planned(&mut rig), before);
    // As one of the album's own does.
    rig.sql("UPDATE release SET display_image_id = 900");
    assert_ne!(planned(&mut rig), before);
}

#[test]
fn plan_from_plays_waits_while_they_are_rebuilt() {
    let at = rig();
    at.rule(
        1,
        "in_order",
        "tracks",
        ListKind::Tracks,
        only_albums(Predicate::PlayedWithin { days: 30 }),
        "NULL",
    );
    at.inputs().unwrap();
    at.sql("UPDATE library_meta SET history_rebuild_pending = 1");
    assert!(matches!(
        at.inputs(),
        Err(ListError::Engine(crate::Error::HistoryRebuilding))
    ));
    at.sql("UPDATE library_meta SET history_rebuild_pending = 0");
    at.inputs().unwrap();
}

fn only_albums(predicate: Predicate) -> Query {
    Query {
        filter: Some(Filter {
            version: 1,
            predicate,
        }),
        ..Query::default()
    }
}

/// A stored rule with a list or an order this server does not know is read as
/// it is stored, and no plan chooses tracks by it.
#[test]
fn stored_rule_with_unknown_word_is_read_but_not_planned() {
    for (list, key) in [("playlists", "title"), ("tracks", "tempo")] {
        let at = rig();
        let query = Query {
            sort: Some(vec![Sort {
                key: SortKey::parse(key),
            }]),
            ..Query::default()
        };
        at.want_everything();
        at.rule(
            2,
            "in_order",
            "tracks",
            ListKind::parse(list),
            query.clone(),
            "NULL",
        );
        let read = at.library.sync_target(TARGET).unwrap().unwrap();
        assert_eq!(read.rules[1].list, ListKind::parse(list));
        assert_eq!(read.rules[1].query, query);
        assert!(matches!(at.inputs(), Err(ListError::Invalid(_))), "{list}");
        assert!(at.library.sync_rule_claims(TARGET).unwrap().is_empty());
    }
}

#[test]
fn a_file_is_worked_out_from_the_library_with_the_best_that_is_known_of_its_size() {
    let at = rig();
    let (a0, a1) = (at.appearance_id(0), at.appearance_id(1));
    at.want_everything();
    let inputs = at.inputs().unwrap();
    let file = |inputs: &SyncInputs, n: i64| inputs.tracks[&n].file.clone().unwrap();
    // A FLAC within the ceilings is sent as it is, at its own length.
    let as_is = file(&inputs, a0);
    assert_eq!(
        as_is.size,
        FileSize {
            bytes: ALBUM[0].title.len() as u64,
            exact: true
        }
    );
    assert_eq!((as_is.encode_ms, as_is.to.codec.as_str()), (0, "flac"));
    let (master, sent, tags, art) = inputs.recipe(a0).unwrap();
    assert_eq!(master.path, at.master(ALBUM[0].file));
    assert!(matches!(sent, crate::transcode::Sent::AsIs(_)));
    assert_eq!(tags.title.as_deref(), Some("Paper Kites"));
    assert_eq!(tags.replay_gain.track.gain_db, Some(-6.5));
    assert_eq!(
        (art, tags.id.unwrap().appearance),
        (None, at.appearances[0])
    );
    // Two of them are above a CD, one of those encoded once.
    at.sql(
        "UPDATE audio_asset SET sample_rate_hz = 88200 WHERE id IN (1, 2);
         UPDATE source_item SET size_bytes = 1000000;",
    );
    let first_hash: Vec<u8> = at
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT audio_hash FROM audio_asset WHERE id = 1",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    let known = |cached: bool| {
        let device = FolderDriver::new(PLAYS.to_vec(), None).description();
        at.library
            .sync_inputs(TARGET, at.server, &at.roots(), &device, |_, asset, _| {
                let known = asset.hash.as_bytes()[..] == first_hash[..];
                Ok(known.then_some((400_000, cached)))
            })
            .unwrap()
    };
    let inputs = known(false);
    let first = file(&inputs, a0);
    let around = 4 * 1024 + 62_500;
    assert_eq!(
        first.size,
        FileSize {
            bytes: 400_000 + around,
            exact: false
        }
    );
    assert_eq!(first.encode_ms, 240_000, "it is remembered, and not kept");
    assert_eq!(first.to.sample_rate_hz, 44_100);
    assert_eq!(first.how, ritornel_contract::DeviceHow::Resample);
    // Half its master's length, and then what the first really came to.
    let second = file(&inputs, a1);
    assert_eq!(
        second.size,
        FileSize {
            bytes: 400_000 + around,
            exact: false
        }
    );
    assert_eq!(file(&known(true), a0).encode_ms, 0);
    assert_ne!(first.key, as_is.key);
    assert_eq!(
        first.key.changed_since(&as_is.key),
        Some(crate::transcode::Changed::Format)
    );
    // What was written before is about as long as it was, whatever its tags,
    // and just as long where nothing changed.
    at.sql(&format!(
        "INSERT INTO device_object
           (device_id, epoch_id, track_id, source_item_id, source_revision_id, object_key,
            projection_key, size_bytes, sampled_hash, file_hash, written_at_ms, rev)
         VALUES (1, 1, {a1}, 2, 2, 'Music/x.flac', X'{}', 333, zeroblob(32), zeroblob(32), 1, 1);
         UPDATE track SET display_title = 'Lanterns' WHERE id = {a1};",
        hex(second.key.as_bytes())
    ));
    at.sql(&format!(
        "UPDATE track SET display_title = 'Lanternfish' WHERE id = {a1}"
    ));
    let unchanged = file(&at.inputs().unwrap(), a1).size;
    assert_eq!((unchanged.bytes, unchanged.exact), (333, true));
    at.sql(&format!(
        "UPDATE track SET display_title = 'Lanterns' WHERE id = {a1}"
    ));
    let third = file(&at.inputs().unwrap(), a1);
    assert_eq!(
        third.size,
        FileSize {
            bytes: 333,
            exact: false
        }
    );
    assert_eq!(
        third.key.changed_since(&second.key),
        Some(crate::transcode::Changed::Tags)
    );
}

#[test]
fn a_plan_waits_for_replay_gain_and_refuses_a_format_the_device_does_not_play() {
    let at = rig();
    let (a0, a1) = (at.appearance_id(0), at.appearance_id(1));
    at.want_everything();
    let plays = |plays: &[&'static str]| {
        let device = FolderDriver::new(plays.to_vec(), None).description();
        at.library
            .sync_inputs(TARGET, at.server, &at.roots(), &device, |_, _, _| Ok(None))
    };
    assert!(plays(PLAYS).is_ok());
    assert!(matches!(plays(&["mp3"]), Err(ListError::Invalid(_))));
    // A lossy file in a format the device does not play, and one with none.
    at.sql("UPDATE audio_asset SET lossless = 0, codec = 'aac' WHERE id = 1");
    at.sql("UPDATE source_item SET missing_since_ms = 5 WHERE id = 2");
    let inputs = plays(PLAYS).unwrap();
    assert_eq!(inputs.tracks[&a0].file, Err(Unmade::NoFormat));
    assert_eq!(inputs.tracks[&a1].file, Err(Unmade::NoMaster));
    at.sql("UPDATE source_item_facts SET gain_read = 0 WHERE revision_id = 3");
    let unread = plays(PLAYS);
    assert!(matches!(
        unread,
        Err(ListError::Engine(crate::Error::ReplayGainUnread))
    ));
    // One that is not to be sent holds up no other.
    at.sql("UPDATE sync_rule SET row_limit = 2");
    assert_eq!(plays(PLAYS).unwrap().tracks.len(), 2);
}

#[test]
fn plan_waits_only_for_the_gain_of_the_copy_it_picks() {
    let at = rig();
    let a0 = at.appearance_id(0);
    at.want_everything();
    at.sql("UPDATE sync_rule SET row_limit = 1");
    // The first song has a lossy copy as well, which is not picked.
    let (picked, other) = (ALBUM[0].file, ALBUM[3].file);
    at.sql(&format!(
        "UPDATE placement
         SET (track_id, recording_id) = (SELECT id, recording_id FROM track WHERE id = {a0})
         WHERE source_item_id = (SELECT id FROM source_item WHERE provider_key = '{other}');
         UPDATE audio_asset SET lossless = 0, codec = 'mp3'
         WHERE id = (SELECT sr.audio_asset_id FROM source_item si
                     JOIN source_item_revision sr ON sr.id = si.current_revision_id
                     WHERE si.provider_key = '{other}');"
    ));
    let copies = format!("SELECT count(*) FROM placement WHERE track_id = {a0}");
    assert_eq!(at.count(&copies), 2);
    let unread = |file: &str| {
        at.sql(&format!(
            "UPDATE source_item_facts SET gain_read = revision_id <> (
               SELECT current_revision_id FROM source_item WHERE provider_key = '{file}')"
        ));
        at.inputs()
    };
    let (master, ..) = unread(other).unwrap().recipe(a0).unwrap();
    assert_eq!(master.path, at.master(picked));
    assert!(matches!(
        unread(picked),
        Err(ListError::Engine(crate::Error::ReplayGainUnread))
    ));
}

#[test]
fn a_folders_place_is_this_machines_alone() {
    let at = rig();
    let (one, two) = (Token([1; 16]), Token([2; 16]));
    let path = at.folder();
    assert_eq!(at.servers.sync_root(one).unwrap(), None);
    at.servers.bind_sync_root(one, &path).unwrap();
    assert_eq!(at.servers.sync_root(one).unwrap(), Some(path.clone()));
    let moved = at.scratch.path().join("moved");
    at.servers.bind_sync_root(one, &moved).unwrap();
    at.servers.bind_sync_root(two, &path).unwrap();
    assert_eq!(
        at.servers.sync_roots().unwrap(),
        [(one, moved.clone()), (two, path)]
    );
    // One folder is one target's.
    at.servers.bind_sync_root(two, &moved).unwrap();
    assert_eq!(at.servers.sync_roots().unwrap(), [(two, moved)]);
    at.servers.unbind_sync_root(two).unwrap();
    assert!(at.servers.sync_roots().unwrap().is_empty());
}
