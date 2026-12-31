//! The records of runs: what is written down before a device is asked for
//! anything, and what after.

use std::sync::Arc;

use ritornel_contract::{
    DeviceAmount, DeviceBasis, DeviceChoice, DeviceFormat, DeviceHiRes, DeviceKind, DeviceLogging,
    DeviceOutcome, DeviceResolution, DeviceRoom, DeviceSetup, DeviceSpace, SyncActionErrorCode,
    SyncActionKind as Kind, SyncActionReason as Reason, SyncRunError, SyncRunErrorCode,
    SyncStepName,
};
use ritornel_device::{
    Digest, Expected, ObjectKey, ObjectKeyKind, ObjectPath, RootMarker, Signature, Token,
    VolumeIdentity,
};
use ritornel_store::{InvalidationSet, WriteScope};

use ritornel_playback::test_helpers::{ALBUM, Track};

fn catalog(library: &LibraryStore, server: Id, tracks: &[Track]) -> (Vec<Id>, Vec<i64>) {
    ritornel_playback::test_helpers::try_catalog(library, server, tracks).unwrap()
}
use crate::sync::*;
use crate::testing::{CountingEntropy, FixedClock};
use crate::transcode::ProjectionKey;
use crate::{Command, Error, Fingerprint, Id, LibraryStore, ServerStore, WriteRequest};

const T0: i64 = 1_794_776_400_000;
const ROOT: Token = Token([0xe1; 16]);

struct Rig {
    clock: Arc<FixedClock>,
    library: LibraryStore,
    servers: ServerStore,
    server: Id,
    target: Id,
}

fn request() -> WriteRequest {
    WriteRequest {
        method: "test.sync",
        command: None,
        client: None,
    }
}

fn rig() -> Rig {
    rig_at(None)
}

/// As [`rig`], with the library in a file in `dir` where one is given, so
/// that a read goes on beside a write, as it does in a server.
fn rig_at(dir: Option<&std::path::Path>) -> Rig {
    let clock = Arc::new(FixedClock::at(T0));
    let entropy = Arc::new(CountingEntropy::default());
    let servers = ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let (server, _) = servers.ensure_identity("desk").unwrap();
    let (library, _) = match dir {
        Some(dir) => LibraryStore::create(
            &dir.join("library.db"),
            &server,
            request(),
            |_| String::new(),
            clock.clone(),
            entropy,
        ),
        None => LibraryStore::create_in_memory(
            &server,
            request(),
            |_| String::new(),
            clock.clone(),
            entropy,
        ),
    }
    .unwrap();
    catalog(&library, server.server_id, &ALBUM);
    let added = library
        .add_sync_target(
            request(),
            NewTarget {
                kind: DeviceKind::Folder,
                family: "folder".to_owned(),
                removable: false,
                name: "Invented folder".to_owned(),
                format: DeviceFormat::Lossless {
                    hi_res: DeviceHiRes::AsIs,
                },
                purpose: None,
                cover_px: Some(500),
                layout: "artist_album".to_owned(),
                music_root: "Music".to_owned(),
                identity: TargetIdentity {
                    volume: VolumeIdentity::default(),
                    mtp: None,
                    host: Some(server.server_id),
                    root: Some(ROOT),
                    relative_path: None,
                },
            },
        )
        .unwrap();
    Rig {
        clock,
        library,
        servers,
        server: server.server_id,
        target: added.result_json.parse().unwrap(),
    }
}

fn run_id(n: u8) -> Id {
    Id::from_bytes([n; 16])
}

fn expected(n: u8) -> Expected {
    Expected {
        signature: Signature {
            bytes: u64::from(n),
            sampled: Digest([n; 32]),
        },
        digest: Digest([n; 32]),
    }
}

fn probe() -> StoredProbe {
    StoredProbe {
        read_at_ms: T0,
        model: None,
        firmware: None,
        mode: None,
        logging: DeviceLogging::Unknown,
        device_ms: None,
        host_ms: None,
        log_clock: None,
        host_zone: None,
        notes: Vec::new(),
        filesystem: None,
        speed: None,
        cluster_bytes: 1,
        raw: Vec::new(),
    }
}

fn row(n: u8, kind: Kind, reason: Reason) -> PlanRow {
    PlanRow {
        id: Id::from_bytes([0xa0 | n; 16]),
        kind,
        reason,
        rule: None,
        appearance: None,
        album: None,
        path: Some(format!("Music/{n}.flac")),
        bytes: u64::from(n),
        exact: true,
        state: None,
        error: None,
        ended: false,
        ordinal: u64::from(n),
        detail: RowDetail::default(),
    }
}

impl Rig {
    fn open(&self, n: u8, begin_again: bool) -> Result<(), Error> {
        self.library.open_sync_run(OpenRun {
            run: run_id(n),
            command: run_id(0x80 | n),
            job: run_id(0x40 | n),
            target: self.target,
            host: self.server,
            plan_revision: 1,
            begin_again,
            accept_cut: false,
            skip_retags: false,
        })
    }

    /// A run of `count` adds, frozen and not begun.
    fn frozen(&self, n: u8, count: u8, begin_again: bool) {
        self.frozen_to(n, count, begin_again, None);
    }

    /// As [`Self::frozen`], each action replacing `old` where one is given.
    fn frozen_to(&self, n: u8, count: u8, begin_again: bool, old: Option<(i64, Signature)>) {
        self.open(n, begin_again).unwrap();
        let tracks: Vec<(i64, i64, i64)> = self
            .library
            .read(|connection| {
                let mut statement = connection.prepare(
                    "SELECT ta.id, si.id, si.current_revision_id
                     FROM track ta
                     JOIN source_item si ON si.current_recording_id = ta.recording_id
                     ORDER BY ta.id",
                )?;
                let rows =
                    statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
                Ok(rows.collect::<Result<_, _>>()?)
            })
            .unwrap();
        let actions = (0..count)
            .map(|at| {
                let (appearance, item, revision) = tracks[usize::from(at) % tracks.len()];
                FrozenAction {
                    row: match old {
                        Some(_) => row(at, Kind::Replace, Reason::Tags),
                        None => row(at, Kind::Add, Reason::Rule),
                    },
                    appearance: Some(appearance),
                    source: Some((item, revision)),
                    object: old.map(|(object, _)| object),
                    key: Some(ProjectionKey::from_bytes([7; 32])),
                    expect_old: old.map(|(_, signature)| signature),
                    left_out: None,
                }
            })
            .collect();
        self.library
            .freeze_sync_run(
                run_id(n),
                FrozenRun {
                    session: Token([1; 16]),
                    inventory: Token([2; 16]),
                    inventory_at_ms: T0,
                    library_revision: 1,
                    probe: probe(),
                    actions,
                },
            )
            .unwrap();
        if begin_again {
            self.library.begin_sync_epoch(run_id(n), 1, ROOT).unwrap();
            self.library.sync_set_up(run_id(n)).unwrap();
        }
    }

    fn issue(&self, n: u8, results: Vec<WindowResult>, ordinals: &[u64]) -> Result<(), Error> {
        self.library.sync_window(
            run_id(n),
            ObjectKeyKind::Path,
            ritornel_device::PlaySource::None,
            results,
            ordinals
                .iter()
                .map(|ordinal| Issue {
                    ordinal: *ordinal,
                    expect_new: Some(expected(u8::try_from(*ordinal).unwrap() + 1)),
                    exclude_keys: Vec::new(),
                    carry: None,
                })
                .collect(),
        )
    }

    fn count(&self, sql: &str) -> i64 {
        let sql = sql.to_owned();
        self.library
            .read(move |connection| Ok(connection.query_row(&sql, [], |row| row.get(0))?))
            .unwrap()
    }
}

fn done(ordinal: u64) -> WindowResult {
    WindowResult {
        ordinal,
        settled: Some(Settled::Done { old_remains: false }),
        written_key: None,
        failed: None,
    }
}

#[test]
fn a_window_is_issued_in_the_transaction_that_records_the_one_before() {
    let at = rig();
    at.frozen(1, 3, true);
    assert_eq!(
        at.library.sync_target(at.target).unwrap().unwrap().setup,
        DeviceSetup::Ready
    );
    at.issue(1, Vec::new(), &[0, 1]).unwrap();
    // One that was never issued is no result, and then nothing of it holds.
    assert!(at.issue(1, vec![done(0), done(2)], &[]).is_err());
    assert_eq!(at.count("SELECT count(*) FROM device_object"), 0);
    let failed = WindowResult {
        ordinal: 1,
        settled: Some(Settled::NotDone),
        written_key: None,
        failed: Some(("failed", SyncActionErrorCode::NoSpace, None)),
    };
    at.issue(1, vec![done(0), failed], &[2]).unwrap();
    assert_eq!(at.count("SELECT count(*) FROM device_object"), 1);
    assert_eq!(at.count("SELECT actions_failed FROM sync_run"), 1);
    // Issued once alone.
    assert!(at.issue(1, Vec::new(), &[2]).is_err());
    at.issue(1, vec![done(2)], &[]).unwrap();
    at.library
        .close_sync_run(
            run_id(1),
            DeviceOutcome::FailedInPart,
            None,
            Some(SyncStepName::Finish),
            Some(5),
        )
        .unwrap();
    let target = at.library.sync_target(at.target).unwrap().unwrap();
    assert_eq!((target.tracks, target.write_bps), (2, Some(5)));
    let run = target.last_run.unwrap();
    assert_eq!((run.actions_done, run.actions_failed), (2, 1));
    let rows = at.library.sync_run_rows(run_id(1)).unwrap().unwrap();
    let states: Vec<_> = rows
        .iter()
        .map(|row| row.state.as_deref().unwrap())
        .collect();
    assert_eq!(states, ["done", "failed", "done"]);
    assert_eq!(
        rows[1].error.as_ref().unwrap().0,
        SyncActionErrorCode::NoSpace
    );
    // Nothing is recorded of a run that has ended.
    assert!(at.issue(1, vec![done(2)], &[]).is_err());
}

#[test]
fn a_replacement_begins_at_the_moment_what_it_replaced_ends_whatever_the_clock_does() {
    let at = rig();
    at.frozen(1, 1, true);
    at.issue(1, Vec::new(), &[0]).unwrap();
    at.issue(1, vec![done(0)], &[]).unwrap();
    at.library
        .close_sync_run(
            run_id(1),
            DeviceOutcome::Complete,
            None,
            Some(SyncStepName::Finish),
            None,
        )
        .unwrap();
    // It was asked for at one time and recorded at another, and once the
    // clock was set back between two runs.
    for (n, asked, recorded, began) in [
        (2, T0 + 1000, T0 + 9000, T0 + 1000),
        (3, T0 - 5000, T0 - 4000, T0 + 1000),
    ] {
        at.clock.set(asked);
        let object = at.count("SELECT id FROM device_object WHERE ended_at_ms IS NULL");
        at.frozen_to(n, 1, false, Some((object, expected(1).signature)));
        at.issue(n, Vec::new(), &[0]).unwrap();
        at.clock.set(recorded);
        at.issue(n, vec![done(0)], &[]).unwrap();
        at.library
            .close_sync_run(
                run_id(n),
                DeviceOutcome::Complete,
                None,
                Some(SyncStepName::Finish),
                None,
            )
            .unwrap();
        let ended = format!("SELECT ended_at_ms FROM device_object WHERE id = {object}");
        assert_eq!(at.count(&ended), began);
        assert_eq!(
            at.count("SELECT written_at_ms FROM device_object WHERE ended_at_ms IS NULL"),
            began
        );
    }
    // Nor is a lifetime ever ended before it began.
    at.clock.set(T0 - 9000);
    at.library.forget_sync_target(request(), at.target).unwrap();
    assert_eq!(
        at.count("SELECT count(*) FROM device_object WHERE ended_at_ms < written_at_ms"),
        0
    );
}

#[test]
fn a_target_has_one_run_at_a_time_and_a_command_opens_one() {
    let at = rig();
    at.open(1, true).unwrap();
    at.open(1, true).unwrap();
    assert!(matches!(at.open(2, false), Err(Error::Invalid(_))));
    let closed = at.library.close_open_sync_runs(|_| false).unwrap();
    assert_eq!(closed, vec![(at.target, run_id(1))]);
    let last = at.library.last_sync(at.target).unwrap().unwrap();
    assert_eq!((last.at_ms, last.outcome), (T0, DeviceOutcome::CutOff));
    let cut_run = at.library.sync_run(at.target, run_id(1)).unwrap().unwrap();
    assert_eq!(
        cut_run.error,
        Some(SyncRunError {
            code: SyncRunErrorCode::CutOff,
            detail: None,
        })
    );
    assert_eq!(cut_run.last_step, Some(SyncStepName::Read));
    // Sent again after it has ended, it opens nothing.
    assert!(at.open(1, true).is_err());
    at.open(2, true).unwrap();
    let asked = run_id(0x42);
    let stopped = at.library.close_open_sync_runs(|job| job == asked).unwrap();
    assert_eq!(stopped, vec![(at.target, run_id(2))]);
    assert_eq!(
        at.library.last_sync(at.target).unwrap().unwrap().outcome,
        DeviceOutcome::Stopped
    );
    assert_eq!(
        at.library
            .sync_run(at.target, run_id(2))
            .unwrap()
            .unwrap()
            .error,
        None
    );
    assert!(
        at.library
            .close_open_sync_runs(|_| true)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_later_runs_rows_take_the_place_of_an_earlier_ones_but_for_what_is_in_doubt() {
    let at = rig();
    at.frozen(1, 2, true);
    at.issue(1, Vec::new(), &[0]).unwrap();
    at.library.close_open_sync_runs(|_| false).unwrap();
    assert_eq!(
        at.library
            .sync_run(at.target, run_id(1))
            .unwrap()
            .unwrap()
            .last_step,
        Some(SyncStepName::Copy)
    );
    let rows = at.library.sync_run_rows(run_id(1)).unwrap().unwrap();
    assert_eq!(rows[0].state.as_deref(), Some("issued"));
    assert!(rows[0].ended);
    assert_eq!(
        rows[1].error.as_ref().unwrap().0,
        SyncActionErrorCode::CutOff
    );
    // One that never froze its actions leaves the rows there are.
    at.open(2, false).unwrap();
    at.library
        .close_sync_run(
            run_id(2),
            DeviceOutcome::Failed,
            None,
            Some(SyncStepName::Plan),
            None,
        )
        .unwrap();
    assert!(at.library.sync_run_rows(run_id(1)).unwrap().is_some());
    // The same actions again are rows of their own.
    at.frozen(3, 2, false);
    at.library
        .close_sync_run(
            run_id(3),
            DeviceOutcome::Complete,
            None,
            Some(SyncStepName::Finish),
            None,
        )
        .unwrap();
    let left = at.library.sync_run_rows(run_id(1)).unwrap().unwrap();
    assert_eq!(left.len(), 1);
    let doubts = at
        .library
        .sync_in_doubt(at.target, ObjectKeyKind::Path)
        .unwrap();
    assert_eq!(doubts.len(), 1);
    at.library
        .sync_settle(
            at.target,
            ObjectKeyKind::Path,
            ritornel_device::PlaySource::None,
            vec![DoubtFound {
                row: doubts[0].row,
                new: None,
                metadata_unverified: false,
                old: None,
            }],
        )
        .unwrap();
    at.frozen(4, 0, false);
    at.library
        .close_sync_run(
            run_id(4),
            DeviceOutcome::Complete,
            None,
            Some(SyncStepName::Finish),
            None,
        )
        .unwrap();
    for gone in [1, 3] {
        assert_eq!(at.library.sync_run_rows(run_id(gone)).unwrap(), None);
    }
    assert_eq!(
        at.library.sync_run_rows(run_id(4)).unwrap(),
        Some(Vec::new())
    );
}

#[test]
fn a_marker_that_names_a_run_that_did_not_do_all_of_it_leaves_it_so() {
    let at = rig();
    at.frozen(1, 1, true);
    let marker = RootMarker {
        target: Token(*at.target.as_bytes()),
        root: ROOT,
        epoch: 1,
        run: Some(Token(*run_id(1).as_bytes())),
    }
    .to_text();
    at.library.expect_sync_marker(run_id(1), &marker).unwrap();
    at.library
        .close_sync_run(
            run_id(1),
            DeviceOutcome::FailedInPart,
            None,
            Some(SyncStepName::Finish),
            None,
        )
        .unwrap();
    let state = || at.library.sync_marker(at.target, Some(&marker)).unwrap();
    assert_eq!(state(), MarkerState::Current);
    assert_eq!(
        at.library.last_sync(at.target).unwrap().unwrap().outcome,
        DeviceOutcome::FailedInPart
    );
    // One that crashed as it finished is what its actions say it was.
    at.frozen(2, 1, false);
    let failed = WindowResult {
        ordinal: 0,
        settled: None,
        written_key: None,
        failed: Some(("failed", SyncActionErrorCode::PrepareFailed, None)),
    };
    at.issue(2, vec![failed], &[]).unwrap();
    let marker = marker.replace(
        &Token(*run_id(1).as_bytes()).to_hex(),
        &Token(*run_id(2).as_bytes()).to_hex(),
    );
    at.library.expect_sync_marker(run_id(2), &marker).unwrap();
    at.library.close_open_sync_runs(|_| false).unwrap();
    assert_eq!(
        at.library
            .sync_run(at.target, run_id(2))
            .unwrap()
            .unwrap()
            .error,
        Some(SyncRunError {
            code: SyncRunErrorCode::CutOff,
            detail: None,
        })
    );
    assert!(matches!(
        at.library.sync_marker(at.target, Some(&marker)).unwrap(),
        MarkerState::Finished(_)
    ));
    let settled_run = at.library.sync_run(at.target, run_id(2)).unwrap().unwrap();
    assert_eq!(settled_run.error, None);
    let last = at.library.last_sync(at.target).unwrap().unwrap();
    assert_eq!(last.outcome, DeviceOutcome::FailedInPart);
    assert_eq!(
        (last.actions_total, last.actions_done, last.actions_failed),
        (1, 0, 1)
    );
}

#[test]
fn marker_read_before_run_ends_leaves_its_outcome() {
    let scratch = tempfile::tempdir().unwrap();
    let at = rig_at(Some(scratch.path()));
    at.frozen(1, 1, true);
    at.issue(1, Vec::new(), &[0]).unwrap();
    at.issue(1, vec![done(0)], &[]).unwrap();
    let marker = RootMarker {
        target: Token(*at.target.as_bytes()),
        root: ROOT,
        epoch: 1,
        run: Some(Token(*run_id(1).as_bytes())),
    }
    .to_text();
    at.library.expect_sync_marker(run_id(1), &marker).unwrap();
    let (holding, held) = std::sync::mpsc::channel();
    let (go, going) = std::sync::mpsc::channel::<()>();
    let (looked, finished) = std::sync::mpsc::channel();
    let (library, target, text) = (&at.library, at.target, &marker);
    let state = std::thread::scope(|scope| {
        // The run ends, in part, by its own say, while the marker is
        // looked at: what its actions alone say would make it complete.
        scope.spawn(move || {
            let scoped = request().scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
            library
                .write(scoped, move |write| {
                    holding.send(()).unwrap();
                    going.recv().unwrap();
                    write.connection().execute(
                        "UPDATE sync_run SET outcome = 'failed_in_part', ended_at_ms = ?1",
                        [T0],
                    )?;
                    Ok(String::new())
                })
                .unwrap();
        });
        held.recv().unwrap();
        scope.spawn(move || {
            looked
                .send(library.sync_marker(target, Some(text)))
                .unwrap()
        });
        // Given time to, the look reads the run as it was before it ended,
        // and then waits for the write. The wait proves only that it cannot
        // finish while the run is ending.
        let early = finished.recv_timeout(std::time::Duration::from_millis(500));
        go.send(()).unwrap();
        assert!(early.is_err(), "a look finished while the run was ending");
        finished.recv().unwrap().unwrap()
    });
    assert_eq!(
        at.library.last_sync(at.target).unwrap().unwrap().outcome,
        DeviceOutcome::FailedInPart
    );
    assert_eq!(state, MarkerState::Current);
}

#[test]
fn a_new_epoch_ends_the_records_of_the_one_before_and_forgetting_ends_them_all() {
    let at = rig();
    at.frozen(1, 1, true);
    at.issue(1, Vec::new(), &[0]).unwrap();
    at.issue(1, vec![done(0)], &[]).unwrap();
    at.library
        .close_sync_run(
            run_id(1),
            DeviceOutcome::Complete,
            None,
            Some(SyncStepName::Finish),
            None,
        )
        .unwrap();
    assert!(at.library.sync_root_used(ROOT).unwrap());
    let root = Token([0xe2; 16]);
    at.open(2, true).unwrap();
    // A marker of an epoch the library has forgotten is outdone.
    assert_eq!(at.library.begin_sync_epoch(run_id(2), 9, root).unwrap(), 9);
    let target = at.library.sync_target(at.target).unwrap().unwrap();
    assert_eq!((target.epoch, target.tracks), (Some((9, root)), 0));
    assert_eq!(target.identities[0].root, Some(root));
    assert_eq!(
        at.count("SELECT count(*) FROM device_object WHERE end_reason = 'epoch_ended'"),
        1
    );
    at.library.close_open_sync_runs(|_| false).unwrap();
    assert!(at.library.has_sync_targets().unwrap());
    at.library.forget_sync_target(request(), at.target).unwrap();
    assert!(!at.library.has_sync_targets().unwrap());
    assert!(at.library.sync_target_places().unwrap().is_empty());
    assert!(matches!(
        at.library.forget_sync_target(request(), at.target),
        Err(Error::NotFound(_))
    ));
    // Its runs are history.
    assert_eq!(at.count("SELECT count(*) FROM sync_run"), 2);
}

#[test]
fn a_previews_revision_moves_with_what_it_does_and_its_choices_outlive_it() {
    let at = rig();
    let preview = |fingerprint: u8, rows: Vec<PlanRow>| PlanPreview {
        fingerprint: [fingerprint; 32],
        library_revision: 1,
        basis: DeviceBasis::Live,
        fits: true,
        summary_json: "{}".to_owned(),
        cache: None,
        rows,
        choice_generation: None,
    };
    // Seed a live device_object so device_skip_choice's composite FK holds.
    at.frozen(1, 1, true);
    at.issue(1, Vec::new(), &[0]).unwrap();
    at.issue(1, vec![done(0)], &[]).unwrap();
    at.library
        .close_sync_run(
            run_id(1),
            DeviceOutcome::Complete,
            None,
            Some(SyncStepName::Finish),
            None,
        )
        .unwrap();
    let live_object: i64 = at
        .library
        .read(|db| {
            Ok(db.query_row(
                "SELECT id FROM device_object WHERE ended_at_ms IS NULL LIMIT 1",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    let save = |preview| at.servers.save_sync_plan(at.target, preview).unwrap();
    let mut conflict = row(1, Kind::Conflict, Reason::ChangedOnDevice);
    conflict.detail.conflict = Some(RowConflict {
        library_bytes: Some(10),
        device_bytes: 12,
        device_ms: None,
        signature: "1:ab".to_owned(),
        choice: None,
        object: Some(live_object),
    });
    let rev1 = save(preview(1, vec![conflict.clone()]));
    assert_eq!(save(preview(1, vec![conflict.clone()])), rev1);
    let rows = at.servers.sync_plan_rows(at.target, rev1).unwrap();
    assert_eq!((rows.len(), &rows[0].path), (1, &conflict.path));
    let command = |n: u8| Command {
        id: Id::from_bytes([n; 16]),
        fingerprint: Fingerprint::of("devices.resolve", &[n]),
    };
    let choose = |n: u8, revision: u64, choice| {
        let one = DeviceResolution {
            sync_action_id: conflict.id.into(),
            signature: "1:ab".to_owned(),
            choice,
        };
        at.servers.choose_sync(
            &at.library,
            WriteRequest {
                method: "devices.resolve",
                command: Some(command(n)),
                client: None,
            },
            at.target,
            revision,
            None,
            &[one],
        )
    };
    assert!(choose(1, rev1, DeviceChoice::Skip).unwrap().is_some());
    // A second resolve against the same superseded plan revision is rejected.
    assert!(matches!(
        choose(2, rev1, DeviceChoice::KeepDevice),
        Err(ChooseSyncError::PlanStale)
    ));
    // Replaying command 1 succeeds without changing anything.
    assert!(choose(1, rev1, DeviceChoice::Skip).unwrap().is_some());
    // Saving a fresh preview advances the revision and allows the next resolve.
    let rev2 = save(preview(1, vec![conflict.clone()]));
    assert!(rev2 > rev1);
    assert!(choose(2, rev2, DeviceChoice::KeepDevice).unwrap().is_some());
    // Sent again after revision moved on, command 1 still changes nothing.
    assert!(choose(1, rev1, DeviceChoice::Skip).unwrap().is_some());
    let rev3 = save(preview(2, Vec::new()));
    assert!(rev3 > rev2);
    assert_eq!(at.servers.sync_plan_rows(at.target, rev2), None);
    assert_eq!(at.servers.sync_plan_rows(at.target, rev3), Some(Vec::new()));
    // It is of the file that is recorded: once that is another, it has been
    // carried out, and its own record is let go of when there is one.
    let recorded = |object: i64| Baseline {
        object,
        appearance: 1,
        id: Id::from_bytes([1; 16]),
        album: None,
        object_key: ObjectKey::Path(ObjectPath::new("Music/1.flac").unwrap()),
        key: ProjectionKey::from_bytes([7; 32]),
        signature: expected(1).signature,
    };
    let choices = |object| {
        at.servers
            .sync_choices(&at.library, at.target, &[recorded(object)])
            .unwrap()
    };
    assert_eq!(choices(live_object).len(), 1);
    assert_eq!(choices(live_object)[0].choice, DeviceChoice::KeepDevice);
    assert!(choices(live_object)[0].offered);
    assert!(choices(live_object + 1).is_empty());
    at.servers.choices_carried_out(at.target);
    assert!(choices(live_object).is_empty());
    let rev4 = save(preview(3, vec![conflict.clone()]));
    assert!(rev4 > rev3);
    assert!(choose(3, rev4, DeviceChoice::Skip).unwrap().is_some());
    at.servers.choices_carried_out(at.target);
    assert_eq!(choices(live_object).len(), 1);
    at.library.forget_sync_target(request(), at.target).unwrap();
    at.servers.delete_sync_plan(at.target).unwrap();
    assert!(choices(live_object).is_empty());
    assert_eq!(at.servers.sync_plan(at.target).unwrap(), None);
}

#[test]
fn a_changed_file_stays_in_doubt_until_a_later_run_says_what_it_is() {
    let at = rig();
    at.frozen(1, 1, true);
    at.issue(1, Vec::new(), &[0]).unwrap();
    at.issue(1, vec![done(0)], &[]).unwrap();
    let close = |n: u8, outcome| {
        at.library
            .close_sync_run(run_id(n), outcome, None, Some(SyncStepName::Finish), None)
            .unwrap();
    };
    close(1, DeviceOutcome::Complete);
    let object = at.count("SELECT id FROM device_object WHERE ended_at_ms IS NULL");
    let replacing = Some((object, expected(1).signature));
    let conflict = WindowResult {
        ordinal: 0,
        settled: None,
        written_key: None,
        failed: Some(("conflict", SyncActionErrorCode::ChangedOnDevice, None)),
    };
    let doubted = || {
        at.library
            .sync_recorded(at.target, ObjectKeyKind::Path)
            .unwrap()
            .1
            .len()
    };
    let held = |n: u8| {
        at.count(&format!(
            "SELECT count(*) FROM sync_action a JOIN sync_run r ON r.id = a.run_id
             WHERE hex(r.public_uuid) = '{}' AND a.state = 'conflict'",
            format!("{n:02X}").repeat(16)
        ))
    };
    at.frozen_to(2, 1, false, replacing);
    at.issue(2, vec![conflict.clone()], &[]).unwrap();
    close(2, DeviceOutcome::FailedInPart);
    assert_eq!((held(2), doubted()), (1, 1));
    // One that came to no end took nothing's place.
    at.frozen(3, 1, false);
    close(3, DeviceOutcome::Stopped);
    assert!(at.library.sync_run_rows(run_id(2)).unwrap().is_some());
    // Nor does one that says nothing of the file.
    at.frozen(4, 0, false);
    close(4, DeviceOutcome::Complete);
    assert_eq!((held(2), doubted()), (1, 1));
    assert_eq!(at.library.sync_run_rows(run_id(2)).unwrap(), None);
    // One that finds it changed too says so itself.
    at.frozen_to(5, 1, false, replacing);
    at.issue(5, vec![conflict], &[]).unwrap();
    close(5, DeviceOutcome::FailedInPart);
    assert_eq!((held(2), held(5), doubted()), (0, 1, 1));
    // Once the file is another's, nothing is left in doubt.
    at.frozen_to(6, 1, false, replacing);
    at.issue(6, Vec::new(), &[0]).unwrap();
    at.issue(6, vec![done(0)], &[]).unwrap();
    close(6, DeviceOutcome::Complete);
    assert_eq!((held(5), doubted()), (0, 0));
}

#[test]
fn a_folder_is_found_by_its_new_root_wherever_a_crash_left_it() {
    let at = rig();
    let path = std::env::temp_dir().join("invented-folder");
    let to = Token([0xe2; 16]);
    at.servers.bind_sync_root(ROOT, &path).unwrap();
    let found = |root| at.servers.sync_folder(at.target, root).unwrap();
    // Before the library knew of it, it is where it was.
    at.servers.expect_sync_root(at.target, ROOT, to).unwrap();
    assert_eq!(found(ROOT), Some(path.clone()));
    // After, it is there by the new one alone.
    assert_eq!(found(to), Some(path.clone()));
    assert_eq!(at.servers.sync_roots().unwrap(), [(to, path.clone())]);
    assert_eq!(found(ROOT), None);
    assert_eq!(found(Token([0xe3; 16])), None);
    assert_eq!(found(to), Some(path));
}

#[test]
fn an_eject_is_begun_before_it_is_asked_and_no_other_command_changes_what_it_came_to() {
    let at = rig();
    let command = |n: u8| Command {
        id: Id::from_bytes([n; 16]),
        fingerprint: Fingerprint::of("devices.eject", &[n]),
    };
    let of = |n: u8| at.servers.eject(&command(n)).unwrap();
    let begin = |n: u8, arrival| {
        at.servers
            .begin_eject(
                command(n),
                "devices.eject",
                run_id(9),
                arrival,
                vec![at.target],
            )
            .unwrap()
    };
    let begun = |arrival| {
        Some(Eject::Begun {
            boot: run_id(9),
            arrival,
            at_ms: T0,
            devices: vec![at.target],
        })
    };
    assert_eq!(of(1), None);
    begin(1, 3);
    assert_eq!(of(1), begun(3));
    // One that was not ejected may be asked for again.
    at.servers
        .end_eject(&at.library, command(1), None, None)
        .unwrap();
    assert_eq!(of(1), None);
    begin(1, 4);
    begin(2, 4);
    at.servers
        .end_eject(&at.library, command(2), Some(Eject::Done), Some(T0))
        .unwrap();
    assert_eq!((of(1), of(2)), (begun(4), Some(Eject::Done)));
    assert_eq!(at.library.sync_ejected_at(at.target).unwrap(), Some(T0));
    // Asked again at the arrival it was begun at, it goes on.
    assert_eq!(Some(begin(1, 4)), begun(4));
    // At another, what it was asked of may have gone and come again.
    assert_eq!(begin(1, 5), Eject::Refused);
    assert_eq!(of(1), Some(Eject::Refused));
    // What either came to stays, whatever is asked or said of it.
    for (n, came_to) in [(1, Eject::Refused), (2, Eject::Done)] {
        for arrival in [4, 6] {
            assert_eq!(begin(n, arrival), came_to);
        }
        for said in [None, Some(Eject::Done), Some(Eject::Refused)] {
            let held = at
                .servers
                .end_eject(&at.library, command(n), said, None)
                .unwrap();
            assert_eq!(held, Some(came_to.clone()));
        }
        assert_eq!(of(n), Some(came_to));
    }
    // The same ID asks for the same.
    let other = Command {
        id: command(1).id,
        fingerprint: Fingerprint::of("devices.eject", b"another"),
    };
    assert!(matches!(
        at.servers.eject(&other),
        Err(Error::CommandMismatch { .. })
    ));
}

#[test]
fn sync_music_aggregates_duplicate_live_objects_by_canonical_appearance() {
    let at = rig();
    // Freeze two actions pointing at two distinct appearances, then redirect
    // the second appearance onto the first so both live sync_objects resolve
    // to the same canonical appearance.
    at.clock.set(T0);
    at.frozen(1, 2, true);
    at.issue(1, Vec::new(), &[0]).unwrap();
    at.clock.set(T0 + 1_000);
    at.issue(1, vec![done(0)], &[1]).unwrap();
    at.clock.set(T0 + 2_000);
    at.issue(1, vec![done(1)], &[]).unwrap();
    at.library
        .close_sync_run(
            run_id(1),
            DeviceOutcome::Complete,
            None,
            Some(SyncStepName::Finish),
            None,
        )
        .unwrap();

    // Two distinct tracks before redirect.
    let before = at.library.sync_music(at.target, true).unwrap();
    assert_eq!(before.len(), 2);
    assert_eq!(before[0].album_tracks, Some(4));
    let target_before = at.library.sync_target(at.target).unwrap().unwrap();
    assert_eq!((target_before.tracks, target_before.albums), (2, 1));

    // Point the second track at the first via entity_successor.
    let scoped = request().scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
    at.library
        .write(scoped, |write| {
            let mut ids = write
                .connection()
                .prepare("SELECT id FROM track ORDER BY id LIMIT 2")?;
            let pair: Vec<i64> = ids.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
            write.connection().execute(
                "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                 VALUES (?2, 'track', ?1, ?3)",
                (pair[0], pair[1], write.rev()),
            )?;
            Ok(String::new())
        })
        .unwrap();

    // Both sync_music and target.tracks collapse to one canonical track whose
    // size is the sum of the two live objects (1 + 2 = 3) and written_at_ms is
    // the later write (action 1 was issued at T0 + 1_000, action 0 at T0).
    let after = at.library.sync_music(at.target, false).unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].bytes, 3);
    assert_eq!(after[0].written_at_ms, T0 + 1_000);
    assert_eq!(after[0].album_tracks, None);
    let target_after = at.library.sync_target(at.target).unwrap().unwrap();
    assert_eq!((target_after.tracks, target_after.albums), (1, 1));
}

#[test]
fn consuming_a_preview_deletes_it_preserves_cache_and_forces_a_new_revision() {
    let at = rig();
    let cache = |tracks: u64| TargetCache {
        room: DeviceRoom {
            capacity_bytes: 100,
            limit_bytes: None,
            reserve_bytes: 0,
            now: DeviceSpace {
                managed_bytes: 10,
                unmanaged_bytes: 0,
                free_bytes: 90,
            },
            after: None,
            over_bytes: None,
            basis: DeviceBasis::LastSeen,
        },
        wanted: vec![(
            Id::from_bytes([1; 16]),
            DeviceAmount {
                tracks,
                ..DeviceAmount::default()
            },
        )],
    };
    let preview = |fingerprint: u8| PlanPreview {
        fingerprint: [fingerprint; 32],
        library_revision: 1,
        basis: DeviceBasis::Live,
        fits: true,
        summary_json: "{}".to_owned(),
        cache: Some(cache(1)),
        rows: vec![row(1, Kind::Add, Reason::Rule)],
        choice_generation: None,
    };
    let rev1 = at.servers.save_sync_plan(at.target, preview(1)).unwrap();
    assert!(at.servers.sync_plan(at.target).unwrap().is_some());
    assert!(at.servers.sync_plan_rows(at.target, rev1).is_some());
    assert_eq!(at.servers.sync_target_cache(at.target), Some(cache(1)));

    // Wrong fingerprint or wrong revision leaves the plan untouched.
    assert!(
        !at.servers
            .consume_sync_plan(at.target, rev1, Some([9; 32]), None)
            .unwrap()
    );
    assert!(
        !at.servers
            .consume_sync_plan(at.target, rev1 + 1, Some([1; 32]), None)
            .unwrap()
    );
    assert!(at.servers.sync_plan(at.target).unwrap().is_some());

    // Matching revision and fingerprint atomically deletes `sync_plan` while
    // updating `sync_target_cache` in the same transaction.
    assert!(
        at.servers
            .consume_sync_plan(at.target, rev1, Some([1; 32]), Some(cache(2)),)
            .unwrap()
    );
    assert!(at.servers.sync_plan(at.target).unwrap().is_none());
    assert_eq!(at.servers.sync_plan_rows(at.target, rev1), None);
    assert_eq!(at.servers.sync_target_cache(at.target), Some(cache(2)));
    // A second consume on the same revision returns false.
    assert!(
        !at.servers
            .consume_sync_plan(at.target, rev1, Some([1; 32]), None)
            .unwrap()
    );

    // A fresh save after consuming advances plan_revision strictly even when
    // the fingerprint matches.
    let rev2 = at.servers.save_sync_plan(at.target, preview(1)).unwrap();
    assert!(rev2 > rev1);
    assert!(at.servers.sync_plan(at.target).unwrap().is_some());
    assert!(at.servers.sync_plan_rows(at.target, rev2).is_some());

    // `clear_sync_plan` drops the plan row without touching `sync_target_cache`.
    at.servers.clear_sync_plan(at.target);
    assert!(at.servers.sync_plan(at.target).unwrap().is_none());
    assert!(at.servers.sync_target_cache(at.target).is_some());
}

#[test]
fn not_started_run_preserves_last_sync_and_records_last_step() {
    let at = rig();
    at.frozen(1, 1, true);
    at.issue(1, Vec::new(), &[0]).unwrap();
    at.issue(1, vec![done(0)], &[]).unwrap();
    at.library
        .close_sync_run(
            run_id(1),
            DeviceOutcome::Complete,
            None,
            Some(SyncStepName::Finish),
            None,
        )
        .unwrap();

    at.clock.set(T0 + 5_000);
    at.open(2, false).unwrap();
    let expected_error = SyncRunError {
        code: SyncRunErrorCode::PlanStale,
        detail: None,
    };
    at.library
        .close_sync_run(
            run_id(2),
            DeviceOutcome::NotStarted,
            Some(expected_error.clone()),
            Some(SyncStepName::Plan),
            None,
        )
        .unwrap();

    let last = at.library.last_sync(at.target).unwrap().unwrap();
    assert_eq!((last.at_ms, last.outcome), (T0, DeviceOutcome::Complete));
    let latest = at
        .library
        .sync_target(at.target)
        .unwrap()
        .unwrap()
        .last_run
        .unwrap();
    assert_eq!(latest.outcome, Some(DeviceOutcome::NotStarted));
    assert_eq!(latest.error, Some(expected_error));
    assert_eq!(latest.last_step, Some(SyncStepName::Plan));
}

/// Whether `result` is the refusal of a word this server does not know.
fn refused_unknown<T: std::fmt::Debug>(result: Result<T, Error>) -> bool {
    matches!(result, Err(Error::Corrupt(why)) if why.contains("does not know"))
}

#[test]
fn unknown_sync_words_are_refused_when_written() {
    let at = rig();
    at.frozen(1, 1, true);
    at.issue(1, Vec::new(), &[0]).unwrap();
    let too_hot = SyncActionErrorCode::parse("too_hot");
    let failed = WindowResult {
        failed: Some(("failed", too_hot.clone(), None)),
        ..done(0)
    };
    assert!(refused_unknown(at.issue(1, vec![failed], &[])));
    let melted = SyncRunError {
        code: SyncRunErrorCode::parse("melted"),
        detail: None,
    };
    let close = |error, step| {
        let outcome = DeviceOutcome::Failed;
        at.library
            .close_sync_run(run_id(1), outcome, error, step, None)
    };
    assert!(refused_unknown(close(Some(melted), None)));
    assert!(refused_unknown(close(
        None,
        Some(SyncStepName::parse("defrag"))
    )));
    close(None, Some(SyncStepName::Finish)).unwrap();
    at.open(2, false).unwrap();
    for (reason, left_out) in [
        (Reason::parse("lyrics"), None),
        (Reason::Rule, Some(too_hot)),
    ] {
        let action = FrozenAction {
            row: row(0, Kind::Add, reason),
            appearance: None,
            source: None,
            object: None,
            key: None,
            expect_old: None,
            left_out,
        };
        let frozen = FrozenRun {
            session: Token([1; 16]),
            inventory: Token([2; 16]),
            inventory_at_ms: T0,
            library_revision: 1,
            probe: probe(),
            actions: vec![action],
        };
        assert!(refused_unknown(
            at.library.freeze_sync_run(run_id(2), frozen)
        ));
    }
}

#[test]
fn unknown_sync_words_are_read_as_stored() {
    let at = rig();
    at.frozen(1, 1, true);
    at.issue(1, Vec::new(), &[0]).unwrap();
    at.issue(1, vec![done(0)], &[]).unwrap();
    let error = SyncRunError {
        code: SyncRunErrorCode::Engine,
        detail: None,
    };
    let (outcome, step) = (DeviceOutcome::Failed, Some(SyncStepName::Finish));
    at.library
        .close_sync_run(run_id(1), outcome, Some(error), step, None)
        .unwrap();
    let scoped = request().scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
    at.library
        .write(scoped, |write| {
            write.connection().execute_batch(
                "UPDATE sync_run SET error_code = 'melted';
                 UPDATE sync_action SET reason = 'lyrics', error_code = 'too_hot';",
            )?;
            Ok(String::new())
        })
        .unwrap();
    let run = at.library.sync_run(at.target, run_id(1)).unwrap().unwrap();
    assert_eq!(run.error.unwrap().code, SyncRunErrorCode::parse("melted"));
    let rows = at.library.sync_run_rows(run_id(1)).unwrap().unwrap();
    assert_eq!(rows[0].reason, Reason::parse("lyrics"));
    let (code, _) = rows[0].error.clone().unwrap();
    assert_eq!(code, SyncActionErrorCode::parse("too_hot"));
    // A run that never started stands before it, and its outcome is still
    // the last sync's.
    at.open(2, false).unwrap();
    at.library
        .close_sync_run(run_id(2), DeviceOutcome::NotStarted, None, None, None)
        .unwrap();
    let last = at.library.last_sync(at.target).unwrap().unwrap();
    assert_eq!(last.outcome, DeviceOutcome::Failed);
}

#[test]
fn saved_query_with_unknown_word_is_not_stored() {
    use ritornel_contract::{ListKind, Query, Sort, SortKey};
    let saved = |list: &str, key: &str| SavedQuery {
        list: ListKind::parse(list),
        query: Query {
            sort: Some(vec![Sort {
                key: SortKey::parse(key),
            }]),
            ..Query::default()
        },
    };
    assert!(saved("albums", "plays").json().is_ok());
    for unknown in [saved("playlists", "plays"), saved("albums", "tempo")] {
        assert!(refused_unknown(unknown.json()), "{unknown:?}");
    }
}

/// A stored rule whose filter does not read fails the target and its claims.
/// Reads that do not take the rules, every target's identity and place among
/// them, still answer.
#[test]
fn stored_rule_with_unreadable_filter_fails_reads_of_its_rules_only() {
    use ritornel_contract::SyncRuleSpec;
    use ritornel_contract::{DeviceRole, DeviceUnit, ListKind, ListParams, Query, Sort, SortKey};
    let at = rig();
    let spec = SyncRuleSpec {
        sync_rule_id: (Id::from_bytes([0x56; 16])).into(),
        role: DeviceRole::InOrder,
        list: ListKind::Albums,
        query: Query {
            sort: Some(vec![Sort {
                key: SortKey::Plays,
            }]),
            ..Query::default()
        },
        unit: DeviceUnit::Albums,
        limit: None,
    };
    let rules = TargetChanges {
        rules: Some(vec![spec]),
        ..TargetChanges::default()
    };
    at.library
        .change_sync_target(request(), at.target, rules)
        .unwrap();
    let scoped = request().scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
    at.library
        .write(scoped, |write| {
            let spoil = r#"UPDATE sync_rule SET query_json = json_set(
                query_json, '$.query.filter', json('{"version":1,"where":{"type":"by_mood"}}'))"#;
            write.connection().execute(spoil, [])?;
            Ok(String::new())
        })
        .unwrap();
    let target = at.library.sync_target(at.target);
    assert!(matches!(target, Err(Error::Json(_))), "{target:?}");
    let claims = at.library.sync_rule_claims(at.target);
    assert!(matches!(claims, Err(Error::Json(_))), "{claims:?}");
    let places = at.library.sync_target_places().unwrap();
    assert!(matches!(places.as_slice(), [target] if target.id == at.target));
    at.library
        .list_albums(&ListParams::default(), false)
        .unwrap();
    assert!(at.library.sync_run(at.target, run_id(1)).is_ok());
}

#[test]
fn expected_rules_revision_guards_updates_and_increments_on_save() {
    use ritornel_contract::{DeviceRole, DeviceUnit, ListKind, Query, SyncRuleSpec};
    let at = rig();
    let initial = at.library.sync_target(at.target).unwrap().unwrap();
    assert_eq!(initial.rules_revision, 0);

    let spec = SyncRuleSpec {
        sync_rule_id: (Id::from_bytes([0x55; 16])).into(),
        role: DeviceRole::InOrder,
        list: ListKind::Albums,
        query: Query::default(),
        unit: DeviceUnit::Albums,
        limit: None,
    };

    let err = at
        .library
        .change_sync_target(
            request(),
            at.target,
            TargetChanges {
                rules: Some(vec![spec.clone()]),
                expected_rules_revision: Some(9),
                ..TargetChanges::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, Error::StaleSyncRules { current: 0 }));

    at.library
        .change_sync_target(
            request(),
            at.target,
            TargetChanges {
                rules: Some(vec![spec]),
                expected_rules_revision: Some(0),
                ..TargetChanges::default()
            },
        )
        .unwrap();
    let updated = at.library.sync_target(at.target).unwrap().unwrap();
    assert_eq!(updated.rules_revision, 1);
    assert_eq!(updated.rules.len(), 1);
}

/// Two changes decided on the same older purpose: the first brings the new
/// one's defaults and clears the picture, and the second, made after, finds
/// the purpose kept and brings nothing over that.
#[test]
fn purpose_brings_defaults_only_where_kept_one_differs() {
    use ritornel_contract::DevicePurpose::CarStereo;
    let at = rig();
    let change = |changes| {
        at.library
            .change_sync_target(request(), at.target, changes)
            .unwrap()
    };
    let car = || TargetChanges {
        purpose: Some(CarStereo),
        ..TargetChanges::default()
    };
    change(TargetChanges {
        cover_px: Some(None),
        ..car()
    });
    change(car());
    let kept = at.library.sync_target(at.target).unwrap().unwrap().settings;
    assert_eq!(kept.folder_purpose, Some(CarStereo));
    assert_eq!(kept.format, purpose_defaults(CarStereo).format.into());
    assert_eq!(kept.cover_px, None);
}

#[test]
fn persistent_key_window_records_assigned_key_and_rejects_placeholder_only() {
    let at = rig();
    at.open(1, true).unwrap();
    let (appearance, item, revision): (i64, i64, i64) = at
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT ta.id, si.id, si.current_revision_id
                 FROM track ta
                 JOIN source_item si ON si.current_recording_id = ta.recording_id
                 ORDER BY ta.id LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?)
        })
        .unwrap();
    let mut pending = row(0, Kind::Add, Reason::Rule);
    pending.path = None;
    let proj = ProjectionKey::from_bytes([0x5a; 32]);
    at.library
        .freeze_sync_run(
            run_id(1),
            FrozenRun {
                session: Token([1; 16]),
                inventory: Token([2; 16]),
                inventory_at_ms: T0,
                library_revision: 1,
                probe: probe(),
                actions: vec![FrozenAction {
                    row: pending,
                    appearance: Some(appearance),
                    source: Some((item, revision)),
                    object: None,
                    key: Some(proj),
                    expect_old: None,
                    left_out: None,
                }],
            },
        )
        .unwrap();
    at.library.begin_sync_epoch(run_id(1), 1, ROOT).unwrap();
    at.library.sync_set_up(run_id(1)).unwrap();

    at.library
        .sync_window(
            run_id(1),
            ObjectKeyKind::Persistent,
            ritornel_device::PlaySource::None,
            Vec::new(),
            vec![Issue {
                ordinal: 0,
                expect_new: Some(expected(1)),
                exclude_keys: Vec::new(),
                carry: None,
            }],
        )
        .unwrap();

    // Settling without the device-assigned key is refused (stores no placeholder on the object).
    let missing_key = at.library.sync_window(
        run_id(1),
        ObjectKeyKind::Persistent,
        ritornel_device::PlaySource::None,
        vec![WindowResult {
            ordinal: 0,
            settled: Some(Settled::Done { old_remains: false }),
            written_key: None,
            failed: None,
        }],
        Vec::new(),
    );
    assert!(missing_key.is_err());
    assert_eq!(at.count("SELECT count(*) FROM device_object"), 0);

    // Passing the device-assigned Persistent key records it on the object and action.
    let assigned = ObjectKey::Persistent(0x0100_018d);
    at.library
        .sync_window(
            run_id(1),
            ObjectKeyKind::Persistent,
            ritornel_device::PlaySource::None,
            vec![WindowResult {
                ordinal: 0,
                settled: Some(Settled::Done { old_remains: false }),
                written_key: Some(assigned.clone()),
                failed: None,
            }],
            Vec::new(),
        )
        .unwrap();

    let (baselines, _) = at
        .library
        .sync_recorded(at.target, ObjectKeyKind::Persistent)
        .unwrap();
    assert_eq!(baselines.len(), 1);
    assert_eq!(baselines[0].object_key, assigned);
    assert_eq!(baselines[0].key, proj);
    let stored_action_key: String = at
        .library
        .read(|connection| {
            Ok(
                connection.query_row("SELECT object_key FROM sync_action LIMIT 1", [], |row| {
                    row.get(0)
                })?,
            )
        })
        .unwrap();
    assert_eq!(stored_action_key, assigned.to_storage());
}

#[test]
fn persistent_key_content_settle_zeros_metadata_and_handles_replace_with_old_remains() {
    let at = rig();
    at.open(1, true).unwrap();
    let (appearance, item, revision): (i64, i64, i64) = at
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT ta.id, si.id, si.current_revision_id
                 FROM track ta
                 JOIN source_item si ON si.current_recording_id = ta.recording_id
                 ORDER BY ta.id LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?)
        })
        .unwrap();
    let mut pending_add = row(0, Kind::Add, Reason::Rule);
    pending_add.path = None;
    let proj = ProjectionKey::from_bytes([0xab; 32]);
    at.library
        .freeze_sync_run(
            run_id(1),
            FrozenRun {
                session: Token([1; 16]),
                inventory: Token([2; 16]),
                inventory_at_ms: T0,
                library_revision: 1,
                probe: probe(),
                actions: vec![FrozenAction {
                    row: pending_add,
                    appearance: Some(appearance),
                    source: Some((item, revision)),
                    object: None,
                    key: Some(proj),
                    expect_old: None,
                    left_out: None,
                }],
            },
        )
        .unwrap();
    at.library.begin_sync_epoch(run_id(1), 1, ROOT).unwrap();
    at.library.sync_set_up(run_id(1)).unwrap();
    let pre_existing = ObjectKey::Persistent(0x99);
    at.library
        .sync_window(
            run_id(1),
            ObjectKeyKind::Persistent,
            ritornel_device::PlaySource::None,
            Vec::new(),
            vec![Issue {
                ordinal: 0,
                expect_new: Some(expected(1)),
                exclude_keys: vec![pre_existing.clone()],
                carry: None,
            }],
        )
        .unwrap();
    // Simulate crash while issued.
    at.library.close_open_sync_runs(|_| false).unwrap();

    let doubts = at
        .library
        .sync_in_doubt(at.target, ObjectKeyKind::Persistent)
        .unwrap();
    assert_eq!(doubts.len(), 1);
    assert_eq!(
        doubts[0].target,
        DoubtTarget::ByContent {
            expected: expected(1),
            exclude_keys: vec![pre_existing],
        }
    );
    assert_eq!(doubts[0].old_key, None);

    let first_key = ObjectKey::Persistent(0x200);
    let settled = at
        .library
        .sync_settle(
            at.target,
            ObjectKeyKind::Persistent,
            ritornel_device::PlaySource::None,
            vec![DoubtFound {
                row: doubts[0].row,
                new: Some((first_key.clone(), expected(1))),
                metadata_unverified: true,
                old: None,
            }],
        )
        .unwrap();
    assert_eq!(settled.done, 1);

    let (baselines, _) = at
        .library
        .sync_recorded(at.target, ObjectKeyKind::Persistent)
        .unwrap();
    assert_eq!(baselines.len(), 1);
    assert_eq!(baselines[0].object_key, first_key);
    assert_eq!(baselines[0].key, proj.without_metadata());
    assert_eq!(
        proj.changed_since(&baselines[0].key),
        Some(crate::transcode::Changed::Tags)
    );

    // Now test a persistent-key Replace cut off after upload and before old deletion.
    let old_row = baselines[0].object;
    at.open(2, false).unwrap();
    let mut pending_replace = row(0, Kind::Replace, Reason::Audio);
    pending_replace.path = None;
    let proj2 = ProjectionKey::from_bytes([0xcd; 32]);
    at.library
        .freeze_sync_run(
            run_id(2),
            FrozenRun {
                session: Token([1; 16]),
                inventory: Token([3; 16]),
                inventory_at_ms: T0 + 1000,
                library_revision: 2,
                probe: probe(),
                actions: vec![FrozenAction {
                    row: pending_replace,
                    appearance: Some(appearance),
                    source: Some((item, revision)),
                    object: Some(old_row),
                    key: Some(proj2),
                    expect_old: Some(expected(1).signature),
                    left_out: None,
                }],
            },
        )
        .unwrap();
    at.library
        .sync_window(
            run_id(2),
            ObjectKeyKind::Persistent,
            ritornel_device::PlaySource::None,
            Vec::new(),
            vec![Issue {
                ordinal: 0,
                expect_new: Some(expected(2)),
                exclude_keys: Vec::new(),
                carry: None,
            }],
        )
        .unwrap();
    at.library.close_open_sync_runs(|_| false).unwrap();

    let doubts = at
        .library
        .sync_in_doubt(at.target, ObjectKeyKind::Persistent)
        .unwrap();
    assert_eq!(doubts.len(), 1);
    assert_eq!(
        doubts[0].target,
        DoubtTarget::ByContent {
            expected: expected(2),
            exclude_keys: Vec::new(),
        }
    );
    assert_eq!(doubts[0].old_key, Some(first_key.clone()));

    let second_key = ObjectKey::Persistent(0x201);
    let settled = at
        .library
        .sync_settle(
            at.target,
            ObjectKeyKind::Persistent,
            ritornel_device::PlaySource::None,
            vec![DoubtFound {
                row: doubts[0].row,
                new: Some((second_key.clone(), expected(2))),
                metadata_unverified: true,
                old: Some(expected(1)),
            }],
        )
        .unwrap();
    assert_eq!(settled.done, 1);

    // Both old (still present on device) and new (with zeroed metadata) are live baselines.
    let (baselines, _) = at
        .library
        .sync_recorded(at.target, ObjectKeyKind::Persistent)
        .unwrap();
    assert_eq!(baselines.len(), 2);
    assert_eq!(baselines[0].object_key, first_key);
    assert_eq!(baselines[1].object_key, second_key);
    assert_eq!(baselines[1].key, proj2.without_metadata());
}

#[test]
fn sync_in_doubt_rejects_corrupt_stored_keys_instead_of_settling_silently() {
    let at = rig();
    at.open(1, true).unwrap();
    let (appearance, item, revision): (i64, i64, i64) = at
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT ta.id, si.id, si.current_revision_id
                 FROM track ta
                 JOIN source_item si ON si.current_recording_id = ta.recording_id
                 ORDER BY ta.id LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?)
        })
        .unwrap();
    let mut bad_remove = row(0, Kind::Remove, Reason::Rule);
    bad_remove.path = Some("not-a-valid-persistent-hex-key".to_owned());
    at.library
        .freeze_sync_run(
            run_id(1),
            FrozenRun {
                session: Token([1; 16]),
                inventory: Token([2; 16]),
                inventory_at_ms: T0,
                library_revision: 1,
                probe: probe(),
                actions: vec![FrozenAction {
                    row: bad_remove,
                    appearance: Some(appearance),
                    source: Some((item, revision)),
                    object: None,
                    key: None,
                    expect_old: Some(expected(1).signature),
                    left_out: None,
                }],
            },
        )
        .unwrap();
    at.library.begin_sync_epoch(run_id(1), 1, ROOT).unwrap();
    at.library
        .sync_settle(
            at.target,
            ObjectKeyKind::Persistent,
            ritornel_device::PlaySource::None,
            Vec::new(),
        )
        .unwrap();
    at.library
        .sync_window(
            run_id(1),
            ObjectKeyKind::Persistent,
            ritornel_device::PlaySource::None,
            Vec::new(),
            vec![Issue {
                ordinal: 0,
                expect_new: None,
                exclude_keys: Vec::new(),
                carry: None,
            }],
        )
        .unwrap();
    at.library.close_open_sync_runs(|_| false).unwrap();

    // Must fail loudly rather than decoding old_key as None and settling a removal as Done.
    assert!(
        at.library
            .sync_in_doubt(at.target, ObjectKeyKind::Persistent)
            .is_err()
    );

    // An invalid destination key on an Add also fails loudly (never silently enters ByContent).
    at.open(2, false).unwrap();
    let mut bad_add = row(0, Kind::Add, Reason::Rule);
    bad_add.path = Some("invalid-key".to_owned());
    at.library
        .freeze_sync_run(
            run_id(2),
            FrozenRun {
                session: Token([1; 16]),
                inventory: Token([3; 16]),
                inventory_at_ms: T0 + 1000,
                library_revision: 1,
                probe: probe(),
                actions: vec![FrozenAction {
                    row: bad_add,
                    appearance: Some(appearance),
                    source: Some((item, revision)),
                    object: None,
                    key: Some(ProjectionKey::from_bytes([1; 32])),
                    expect_old: None,
                    left_out: None,
                }],
            },
        )
        .unwrap();
    at.library
        .sync_window(
            run_id(2),
            ObjectKeyKind::Persistent,
            ritornel_device::PlaySource::None,
            Vec::new(),
            vec![Issue {
                ordinal: 0,
                expect_new: Some(expected(1)),
                exclude_keys: Vec::new(),
                carry: None,
            }],
        )
        .unwrap();
    at.library.close_open_sync_runs(|_| false).unwrap();
    assert!(
        at.library
            .sync_in_doubt(at.target, ObjectKeyKind::Persistent)
            .is_err()
    );
}

#[test]
fn record_sync_unmanaged_with_duplicate_names_is_idempotent() {
    let at = rig();
    let dup = vec![
        ritornel_device::Object {
            key: ObjectKey::Persistent(1),
            path: "01 Intro.mp3".to_owned(),
            bytes: 101,
            modified_ms: Some(1),
        },
        ritornel_device::Object {
            key: ObjectKey::Persistent(2),
            path: "01 Intro.mp3".to_owned(),
            bytes: 202,
            modified_ms: Some(2),
        },
    ];
    at.library.record_sync_unmanaged(at.target, &dup).unwrap();
    let rev_after_first = at.count("SELECT rev FROM library_meta");
    at.library.record_sync_unmanaged(at.target, &dup).unwrap();
    let rev_after_second = at.count("SELECT rev FROM library_meta");
    assert_eq!(rev_after_first, rev_after_second);
    let stored = at
        .library
        .sync_unmanaged_objects(at.target, ObjectKeyKind::Persistent)
        .unwrap();
    assert_eq!(stored, dup);
    let (total, files) = at.library.sync_unmanaged(at.target, 0, 10).unwrap();
    assert_eq!(total, 2);
    assert_eq!(files.len(), 2);
}

#[test]
fn record_sync_unmanaged_rejects_forgotten_target() {
    let at = rig();
    let files = vec![ritornel_device::Object {
        key: ObjectKey::Path(ObjectPath::new("Music/extra.mp3").unwrap()),
        path: "Music/extra.mp3".to_owned(),
        bytes: 123,
        modified_ms: Some(1),
    }];
    at.library.record_sync_unmanaged(at.target, &files).unwrap();
    at.library.forget_sync_target(request(), at.target).unwrap();
    assert!(matches!(
        at.library.record_sync_unmanaged(at.target, &files),
        Err(Error::NotFound(_))
    ));
    assert_eq!(at.count("SELECT count(*) FROM device_unmanaged"), 0);
}

mod sync_preview {
    use super::*;
    use ritornel_store::{InvalidationSet, WriteScope};
    use std::collections::HashMap;

    fn seed_live_object(at: &Rig) -> i64 {
        at.frozen(1, 1, true);
        at.issue(1, Vec::new(), &[0]).unwrap();
        at.issue(1, vec![done(0)], &[]).unwrap();
        at.library
            .close_sync_run(
                run_id(1),
                DeviceOutcome::Complete,
                None,
                Some(SyncStepName::Finish),
                None,
            )
            .unwrap();
        at.library
            .read(|db| {
                Ok(db.query_row(
                    "SELECT id FROM device_object WHERE ended_at_ms IS NULL LIMIT 1",
                    [],
                    |row| row.get(0),
                )?)
            })
            .unwrap()
    }

    fn conflict_preview(fingerprint: u8, object: i64, sig: &str) -> (PlanPreview, PlanRow) {
        let mut conflict = row(1, Kind::Conflict, Reason::ChangedOnDevice);
        conflict.detail.conflict = Some(RowConflict {
            library_bytes: Some(10),
            device_bytes: 12,
            device_ms: None,
            signature: sig.to_owned(),
            choice: None,
            object: Some(object),
        });
        let preview = PlanPreview {
            fingerprint: [fingerprint; 32],
            library_revision: 1,
            basis: DeviceBasis::Live,
            fits: true,
            summary_json: "{}".to_owned(),
            cache: None,
            rows: vec![conflict.clone()],
            choice_generation: None,
        };
        (preview, conflict)
    }

    #[test]
    fn plan_revision_advances_across_restart_and_backup_restore() {
        let dir = tempfile::tempdir().unwrap();
        let server_path = dir.path().join("server.db");
        let backup_path = dir.path().join("server.backup.db");
        let backup_1ms_path = dir.path().join("server.backup.1ms.db");
        let backup_same_ms_path = dir.path().join("server.backup.same_ms.db");
        let clock = Arc::new(FixedClock::at(1_760_008_512_415));
        let at = rig();
        let live_object = seed_live_object(&at);

        let boot1 = ServerStore::open(
            &server_path,
            clock.clone(),
            Arc::new(CountingEntropy::default()),
        )
        .unwrap();
        let (preview1, _) = conflict_preview(1, live_object, "1:ab");
        let rev_boot1 = boot1.save_sync_plan(at.target, preview1).unwrap();
        assert!(rev_boot1 >= 1);
        drop(boot1);

        // Snapshot boot 1's server.db as an older backup before boot 2 runs.
        std::fs::copy(&server_path, &backup_path).unwrap();
        std::fs::copy(&server_path, &backup_1ms_path).unwrap();
        std::fs::copy(&server_path, &backup_same_ms_path).unwrap();

        // Reopen on the same server.db in the same clock second: boot 2 issues
        // two changed previews (rev_boot2 and rev_boot2_second) strictly above boot 1.
        let boot2 = ServerStore::open(
            &server_path,
            clock.clone(),
            Arc::new(CountingEntropy::default()),
        )
        .unwrap();
        let (preview2, _) = conflict_preview(2, live_object, "2:cd");
        let rev_boot2 = boot2.save_sync_plan(at.target, preview2).unwrap();
        let (preview2b, _) = conflict_preview(20, live_object, "2b:cd");
        let rev_boot2_second = boot2.save_sync_plan(at.target, preview2b).unwrap();
        assert!(
            rev_boot2 > rev_boot1 && rev_boot2_second == rev_boot2 + 1,
            "rev_boot1={rev_boot1} rev_boot2={rev_boot2} rev_boot2_second={rev_boot2_second}"
        );

        assert!(
            !boot2
                .consume_sync_plan(at.target, rev_boot1, None, None)
                .unwrap()
        );
        let resolve_err = boot2
            .choose_sync(
                &at.library,
                WriteRequest {
                    method: "devices.resolve",
                    command: Some(Command {
                        id: Id::from_bytes([0x41; 16]),
                        fingerprint: Fingerprint::of("devices.resolve", b"stale"),
                    }),
                    client: None,
                },
                at.target,
                rev_boot1,
                Some(DeviceChoice::KeepLibrary),
                &[],
            )
            .unwrap_err();
        assert!(matches!(resolve_err, ChooseSyncError::PlanStale));
        drop(boot2);

        // Case A: restore boot 1's backup just 1 millisecond later with the
        // same deterministic entropy; whole-block stepping ensures boot 2's
        // second revision cannot overlap the restored run's first revision.
        clock.set(1_760_008_512_416);
        let restored_1ms = ServerStore::open(
            &backup_1ms_path,
            clock.clone(),
            Arc::new(CountingEntropy::default()),
        )
        .unwrap();
        let (preview_1ms, _) = conflict_preview(31, live_object, "31:ee");
        let rev_restored_1ms = restored_1ms.save_sync_plan(at.target, preview_1ms).unwrap();
        assert_ne!(rev_restored_1ms, rev_boot2);
        assert_ne!(rev_restored_1ms, rev_boot2_second);
        assert!(
            !restored_1ms
                .consume_sync_plan(at.target, rev_boot2_second, None, None)
                .unwrap()
        );
        drop(restored_1ms);

        // Case B: restore boot 1's backup 1 second later with identical
        // deterministic test entropy.
        clock.set(1_760_008_513_415);
        let restored = ServerStore::open(
            &backup_path,
            clock.clone(),
            Arc::new(CountingEntropy::default()),
        )
        .unwrap();
        let (preview3, _) = conflict_preview(3, live_object, "3:ef");
        let rev_restored = restored.save_sync_plan(at.target, preview3).unwrap();
        assert_ne!(rev_restored, rev_boot2);
        assert_ne!(rev_restored, rev_boot2_second);
        assert!(rev_restored > rev_boot1);
        assert!(
            !restored
                .consume_sync_plan(at.target, rev_boot2, None, None)
                .unwrap()
        );
        assert!(
            !restored
                .consume_sync_plan(at.target, rev_boot2_second, None, None)
                .unwrap()
        );
        let stale_all = restored
            .choose_sync(
                &at.library,
                WriteRequest {
                    method: "devices.resolve",
                    command: Some(Command {
                        id: Id::from_bytes([0x4b; 16]),
                        fingerprint: Fingerprint::of("devices.resolve", b"stale-backup"),
                    }),
                    client: None,
                },
                at.target,
                rev_boot2,
                Some(DeviceChoice::KeepLibrary),
                &[],
            )
            .unwrap_err();
        assert!(matches!(stale_all, ChooseSyncError::PlanStale));
        drop(restored);

        // Case C: restore boot 1's backup at the exact same millisecond as
        // boot 2 using OS entropy; fresh 24-bit whole-block salt avoids overlap.
        clock.set(1_760_008_512_415);
        let restored_same_ms =
            ServerStore::open(&backup_same_ms_path, clock, Arc::new(crate::OsEntropy)).unwrap();
        let (preview4, _) = conflict_preview(4, live_object, "4:01");
        let rev_same_ms = restored_same_ms
            .save_sync_plan(at.target, preview4)
            .unwrap();
        assert_ne!(rev_same_ms, rev_boot2);
        assert_ne!(rev_same_ms, rev_boot2_second);
        assert!(rev_same_ms > rev_boot1);
        assert!(
            !restored_same_ms
                .consume_sync_plan(at.target, rev_boot2, None, None)
                .unwrap()
        );
    }

    #[test]
    fn plan_revision_stays_strictly_increasing_past_16384_blocks_and_across_block_exhaustion() {
        const JS_MAX_SAFE_INT: u64 = (1 << 53) - 1;
        let dir = tempfile::tempdir().unwrap();
        let server_path = dir.path().join("server.db");
        let clock = Arc::new(FixedClock::at(1_760_008_512_415));
        let at = rig();
        let live_object = seed_live_object(&at);

        // Seed the persisted floor past 16,383 24-bit block claims to prove
        // there is no 14-bit epoch rollover on an intact database.
        let seeded_floor: u64 = 16_383 * (1_u64 << 24) * 512;
        let store1 = ServerStore::open(
            &server_path,
            clock.clone(),
            Arc::new(CountingEntropy::default()),
        )
        .unwrap();
        store1
            .transact(move |tx, _, _| {
                tx.execute(
                    "INSERT INTO server_setting (key, value_json)
                     VALUES ('sync.plan_revision_floor', ?1)
                     ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json",
                    [seeded_floor.to_string()],
                )?;
                Ok(())
            })
            .unwrap();

        // Exhaust an entire 512-revision block and cross into the next block
        // in the same process: every single revision must strictly increase
        // and stay within 53-bit JSON safe integers.
        let mut prev = seeded_floor;
        for step in 0..520_u32 {
            let (mut preview, _) = conflict_preview(1, live_object, "1:ab");
            preview.fingerprint[..4].copy_from_slice(&step.to_le_bytes());
            let rev = store1.save_sync_plan(at.target, preview).unwrap();
            assert!(rev > prev, "step={step} rev={rev} prev={prev}");
            assert!(rev <= JS_MAX_SAFE_INT, "rev={rev} exceeded 2^53 - 1");
            prev = rev;
        }
        let persisted_floor: u64 = store1
            .read(|db| {
                let raw: String = db.query_row(
                    "SELECT value_json FROM server_setting WHERE key = 'sync.plan_revision_floor'",
                    [],
                    |row| row.get(0),
                )?;
                Ok(raw.parse().unwrap())
            })
            .unwrap();
        assert!(persisted_floor > prev);
        drop(store1);

        // Reopen (restart) on the same intact DB: revision continues strictly upward.
        let store2 = ServerStore::open(
            &server_path,
            clock.clone(),
            Arc::new(CountingEntropy::default()),
        )
        .unwrap();
        let (preview_after, _) = conflict_preview(9, live_object, "9:ff");
        let rev_after = store2.save_sync_plan(at.target, preview_after).unwrap();
        assert!(rev_after > prev + 1, "rev_after={rev_after} prev={prev}");
        assert!(rev_after <= JS_MAX_SAFE_INT);
        drop(store2);

        // Boundary check: seeding the floor at 2^53 - 512 refuses to issue an
        // out-of-range revision instead of wrapping around.
        let store3 =
            ServerStore::open(&server_path, clock, Arc::new(CountingEntropy::default())).unwrap();
        let near_cap = JS_MAX_SAFE_INT - 512;
        store3
            .transact(move |tx, _, _| {
                tx.execute(
                    "INSERT INTO server_setting (key, value_json)
                     VALUES ('sync.plan_revision_floor', ?1)
                     ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json",
                    [near_cap.to_string()],
                )?;
                Ok(())
            })
            .unwrap();
        let (preview_cap, _) = conflict_preview(10, live_object, "10:ff");
        assert!(matches!(
            store3.save_sync_plan(at.target, preview_cap),
            Err(Error::Corrupt(_))
        ));
    }

    #[test]
    fn paused_resolve_blocks_concurrent_consume_and_replacement_and_recovers_on_write_error() {
        let at = rig();
        let live_object = seed_live_object(&at);
        let (preview1, conflict) = conflict_preview(1, live_object, "1:ab");
        let rev1 = at.servers.save_sync_plan(at.target, preview1).unwrap();

        let (preview2, _) = conflict_preview(2, live_object, "1:ab");
        let resolution = DeviceResolution {
            sync_action_id: conflict.id.into(),
            signature: "1:ab".to_owned(),
            choice: DeviceChoice::Skip,
        };
        let mut replanned_rev = 0_u64;
        let committed_rev = at
            .servers
            .choose_sync_with_hook(
                &at.library,
                WriteRequest {
                    method: "devices.resolve",
                    command: Some(Command {
                        id: Id::from_bytes([0x49; 16]),
                        fingerprint: Fingerprint::of("devices.resolve", b"race"),
                    }),
                    client: None,
                },
                (at.target, rev1),
                None,
                std::slice::from_ref(&resolution),
                || {
                    // During the DB-write window after reservation, run
                    // preflight must NOT be able to consume `rev1`.
                    assert!(
                        !at.servers
                            .consume_sync_plan(at.target, rev1, Some([1; 32]), None)
                            .unwrap()
                    );
                    // A concurrent replan saving a preview computed from old
                    // choices advances the revision but MUST NOT become
                    // consumable while the resolve is still in flight.
                    replanned_rev = at.servers.save_sync_plan(at.target, preview2).unwrap();
                    assert!(replanned_rev > rev1);
                    assert!(at.servers.sync_plan(at.target).unwrap().is_none());
                    assert!(
                        !at.servers
                            .consume_sync_plan(at.target, replanned_rev, Some([2; 32]), None)
                            .unwrap()
                    );
                },
            )
            .unwrap();
        assert!(committed_rev.is_some());
        assert!(
            !at.servers
                .consume_sync_plan(at.target, replanned_rev, Some([2; 32]), None)
                .unwrap()
        );
        assert!(at.servers.sync_plan(at.target).unwrap().is_none());

        // Once the resolve finishes, a fresh replan succeeds and is consumable.
        let (preview3, _) = conflict_preview(3, live_object, "1:ab");
        let rev3 = at.servers.save_sync_plan(at.target, preview3).unwrap();
        assert!(rev3 > replanned_rev);
        assert!(at.servers.sync_plan(at.target).unwrap().is_some());

        // If `choose_sync` fails on a DB write after reserving `target`, the
        // target reservation is released so a subsequent replan immediately
        // restores a consumable preview.
        let scoped = request().scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
        at.library
            .write(scoped, |write| {
                write.connection().execute_batch(
                    "CREATE TEMP TRIGGER fail_skip_write
                     BEFORE INSERT ON device_skip_choice
                     BEGIN
                         SELECT RAISE(ABORT, 'simulated write error');
                     END;",
                )?;
                Ok(String::new())
            })
            .unwrap();
        let write_err = at
            .servers
            .choose_sync(
                &at.library,
                WriteRequest {
                    method: "devices.resolve",
                    command: Some(Command {
                        id: Id::from_bytes([0x4c; 16]),
                        fingerprint: Fingerprint::of("devices.resolve", b"fail-write"),
                    }),
                    client: None,
                },
                at.target,
                rev3,
                None,
                &[resolution],
            )
            .unwrap_err();
        assert!(matches!(write_err, ChooseSyncError::Engine(_)));
        // Reservation dropped cleanly on error; saving a fresh preview installs it.
        let (preview4, _) = conflict_preview(4, live_object, "1:ab");
        let rev4 = at.servers.save_sync_plan(at.target, preview4).unwrap();
        assert!(rev4 > rev3);
        assert!(at.servers.sync_plan(at.target).unwrap().is_some());
        assert!(
            at.servers
                .consume_sync_plan(at.target, rev4, Some([4; 32]), None)
                .unwrap()
        );
    }

    #[test]
    fn stale_planner_resuming_after_resolve_cannot_publish_or_be_resolved() {
        let at = rig();
        let live_object = seed_live_object(&at);
        let (preview1, conflict) = conflict_preview(1, live_object, "1:ab");
        let rev1 = at.servers.save_sync_plan(at.target, preview1).unwrap();

        // Simulate a concurrent planner reading the choice generation before
        // `choose_sync` runs and pausing before calling `save_sync_plan`.
        let pre_resolve_gen = at.servers.sync_choice_generation(at.target);
        let (mut stale_preview, _) = conflict_preview(2, live_object, "1:ab");
        stale_preview.choice_generation = Some(pre_resolve_gen);

        // `choose_sync` commits to completion and releases its reservation.
        let resolution = DeviceResolution {
            sync_action_id: conflict.id.into(),
            signature: "1:ab".to_owned(),
            choice: DeviceChoice::Skip,
        };
        at.servers
            .choose_sync(
                &at.library,
                WriteRequest {
                    method: "devices.resolve",
                    command: Some(Command {
                        id: Id::from_bytes([0x4d; 16]),
                        fingerprint: Fingerprint::of("devices.resolve", b"commit-first"),
                    }),
                    client: None,
                },
                at.target,
                rev1,
                None,
                &[resolution],
            )
            .unwrap();
        assert_ne!(
            at.servers.sync_choice_generation(at.target),
            pre_resolve_gen
        );

        // Now the paused planner resumes and attempts to publish its stale
        // preview: it must NOT become visible, consumable, or resolvable.
        let stale_rev = at.servers.save_sync_plan(at.target, stale_preview).unwrap();
        assert!(stale_rev > rev1);
        assert!(at.servers.sync_plan(at.target).unwrap().is_none());
        assert!(
            !at.servers
                .consume_sync_plan(at.target, stale_rev, Some([2; 32]), None)
                .unwrap()
        );
        let second_resolve = at
            .servers
            .choose_sync(
                &at.library,
                WriteRequest {
                    method: "devices.resolve",
                    command: Some(Command {
                        id: Id::from_bytes([0x4e; 16]),
                        fingerprint: Fingerprint::of("devices.resolve", b"second-resolve"),
                    }),
                    client: None,
                },
                at.target,
                stale_rev,
                Some(DeviceChoice::KeepLibrary),
                &[],
            )
            .unwrap_err();
        assert!(matches!(second_resolve, ChooseSyncError::PlanStale));

        // A fresh planner reading the post-resolve generation publishes cleanly.
        let post_resolve_gen = at.servers.sync_choice_generation(at.target);
        let (mut fresh_preview, _) = conflict_preview(3, live_object, "1:ab");
        fresh_preview.choice_generation = Some(post_resolve_gen);
        let fresh_rev = at.servers.save_sync_plan(at.target, fresh_preview).unwrap();
        assert!(fresh_rev > stale_rev);
        assert!(at.servers.sync_plan(at.target).unwrap().is_some());
    }

    #[test]
    fn duplicate_conflict_choices_converge_across_library_and_ram() {
        let at = rig();
        let live_object = seed_live_object(&at);
        let (mut preview, conflict) = conflict_preview(1, live_object, "1:ab");
        let (_, mut other) = conflict_preview(1, live_object, "2:cd");
        other.id = Id::from_bytes([0xb9; 16]);
        preview.rows.push(other.clone());
        let rev = at.servers.save_sync_plan(at.target, preview).unwrap();

        let resolutions = [
            DeviceResolution {
                sync_action_id: conflict.id.into(),
                signature: "1:ab".to_owned(),
                choice: DeviceChoice::Skip,
            },
            DeviceResolution {
                sync_action_id: other.id.into(),
                signature: "2:cd".to_owned(),
                choice: DeviceChoice::KeepDevice,
            },
            DeviceResolution {
                sync_action_id: conflict.id.into(),
                signature: "1:ab".to_owned(),
                choice: DeviceChoice::KeepLibrary,
            },
        ];
        at.servers
            .choose_sync(
                &at.library,
                WriteRequest {
                    method: "devices.resolve",
                    command: Some(Command {
                        id: Id::from_bytes([0x42; 16]),
                        fingerprint: Fingerprint::of("devices.resolve", b"dup"),
                    }),
                    client: None,
                },
                at.target,
                rev,
                None,
                &resolutions,
            )
            .unwrap();

        // Final choice (KeepLibrary) won in RAM AND no stale Skip remains in library.db.
        assert_eq!(at.count("SELECT count(*) FROM device_skip_choice"), 0);
        let recorded = Baseline {
            object: live_object,
            appearance: 1,
            id: Id::from_bytes([1; 16]),
            album: None,
            object_key: ObjectKey::Path(ObjectPath::new("Music/1.flac").unwrap()),
            key: ProjectionKey::from_bytes([7; 32]),
            signature: expected(1).signature,
        };
        let choices = at
            .servers
            .sync_choices(&at.library, at.target, &[recorded])
            .unwrap();
        let chosen: HashMap<Id, DeviceChoice> =
            choices.iter().map(|one| (one.action, one.choice)).collect();
        assert_eq!(
            chosen,
            HashMap::from([
                (conflict.id, DeviceChoice::KeepLibrary),
                (other.id, DeviceChoice::KeepDevice),
            ])
        );
    }

    #[test]
    fn durable_skip_choice_replays_from_atomic_library_receipt() {
        let at = rig();
        let live_object = seed_live_object(&at);
        let (preview, conflict) = conflict_preview(1, live_object, "1:ab");
        let rev = at.servers.save_sync_plan(at.target, preview).unwrap();
        let cmd = Command {
            id: Id::from_bytes([0x43; 16]),
            fingerprint: Fingerprint::of("devices.resolve", b"skip"),
        };
        let resolution = DeviceResolution {
            sync_action_id: conflict.id.into(),
            signature: "1:ab".to_owned(),
            choice: DeviceChoice::Skip,
        };
        let initial_rev = at
            .servers
            .choose_sync(
                &at.library,
                WriteRequest {
                    method: "devices.resolve",
                    command: Some(cmd),
                    client: None,
                },
                at.target,
                rev,
                None,
                std::slice::from_ref(&resolution),
            )
            .unwrap()
            .expect("durable skip returns committed library revision");

        // The revision and its receipt commit together in the library.
        let stored_receipt = at.library.replay(&cmd).unwrap().unwrap();
        assert_eq!(stored_receipt.revision, initial_rev);
        assert!(!at.servers.device_command_done(&cmd).unwrap());
        assert_eq!(at.count("SELECT count(*) FROM device_skip_choice"), 1);

        // Even with a fresh ServerStore (no preview in RAM, no server.db receipt),
        // replaying the same command returns the exact committed library revision.
        let restarted = ServerStore::open_in_memory(
            Arc::new(FixedClock::at(1_760_000_000_000)),
            Arc::new(CountingEntropy::default()),
        )
        .unwrap();
        let replayed_rev = restarted
            .choose_sync(
                &at.library,
                WriteRequest {
                    method: "devices.resolve",
                    command: Some(cmd),
                    client: None,
                },
                at.target,
                rev,
                None,
                &[resolution],
            )
            .unwrap();
        assert_eq!(replayed_rev, Some(initial_rev));

        // Pure ephemeral choice (no skip added or cleared) returns None and
        // writes only a server.db command_receipt.
        let (mut fresh_preview, conflict2) = conflict_preview(2, live_object, "2:cd");
        fresh_preview.rows[0].id = Id::from_bytes([0xb9; 16]);
        let rev2 = restarted.save_sync_plan(at.target, fresh_preview).unwrap();
        let ephem_cmd = Command {
            id: Id::from_bytes([0x4a; 16]),
            fingerprint: Fingerprint::of("devices.resolve", b"ephem"),
        };
        let ephem_rev = restarted
            .choose_sync(
                &at.library,
                WriteRequest {
                    method: "devices.resolve",
                    command: Some(ephem_cmd),
                    client: None,
                },
                at.target,
                rev2,
                None,
                &[DeviceResolution {
                    sync_action_id: (Id::from_bytes([0xb9; 16])).into(),
                    signature: conflict2.detail.conflict.unwrap().signature,
                    choice: DeviceChoice::KeepLibrary,
                }],
            )
            .unwrap();
        assert_eq!(ephem_rev, None);
        assert!(at.library.replay(&ephem_cmd).unwrap().is_none());
        assert!(restarted.device_command_done(&ephem_cmd).unwrap());
    }

    #[test]
    fn clear_eject_on_attach_prevents_stale_eject_stamp() {
        let at = rig();
        let cmd = Command {
            id: Id::from_bytes([0x44; 16]),
            fingerprint: Fingerprint::of("devices.eject", b"eject"),
        };
        let boot = Id::from_bytes([0x45; 16]);
        at.servers
            .begin_eject(cmd, "devices.eject", boot, 1, vec![at.target])
            .unwrap();

        // Target reattaches before an absent-device eject retry finishes.
        at.servers
            .clear_eject_on_attach(&at.library, at.target)
            .unwrap();
        at.servers
            .end_eject(&at.library, cmd, Some(Eject::Done), Some(9_999))
            .unwrap();
        assert_eq!(at.library.sync_ejected_at(at.target).unwrap(), None);
    }

    #[test]
    fn begin_eject_serializes_with_eject_transition_and_end_eject_orders_writes() {
        let dir = tempfile::tempdir().unwrap();
        let at = rig_at(Some(dir.path()));
        let cmd = Command {
            id: Id::from_bytes([0x46; 16]),
            fingerprint: Fingerprint::of("devices.eject", b"eject-order"),
        };
        let boot = Id::from_bytes([0x47; 16]);
        at.servers
            .begin_eject(cmd, "devices.eject", boot, 1, vec![at.target])
            .unwrap();

        // While `eject_transition` is held (as during `end_eject` or
        // `clear_eject_on_attach`), `begin_eject` must wait so it cannot flip
        // `Begun` to `Refused` between `library.db` and `server.db` writes.
        let held = at.servers.eject_transition.lock().unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let servers = &at.servers;
        let target = at.target;
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let res = servers
                    .begin_eject(cmd, "devices.eject", boot, 2, vec![target])
                    .unwrap();
                done_tx.send(res).unwrap();
            });
            let early = done_rx.recv_timeout(std::time::Duration::from_millis(80));
            drop(held);
            assert!(
                early.is_err(),
                "begin_eject bypassed eject_transition while held: {early:?}"
            );
            assert_eq!(done_rx.recv().unwrap(), Eject::Refused);
        });

        // A failing `library.db` stamp during `end_eject` must leave `server.db`
        // at `Begun` so a retry finishes both databases consistently.
        let cmd2 = Command {
            id: Id::from_bytes([0x48; 16]),
            fingerprint: Fingerprint::of("devices.eject", b"eject-retry"),
        };
        at.servers
            .begin_eject(cmd2, "devices.eject", boot, 2, vec![at.target])
            .unwrap();
        let lib_db = rusqlite::Connection::open(dir.path().join("library.db")).unwrap();
        lib_db
            .execute_batch(
                "CREATE TRIGGER fail_device_eject BEFORE UPDATE OF ejected_at_ms ON device \
                 BEGIN SELECT RAISE(ABORT, 'injected eject failure'); END;",
            )
            .unwrap();
        assert!(
            at.servers
                .end_eject(&at.library, cmd2, Some(Eject::Done), Some(12_345))
                .is_err()
        );
        assert!(matches!(
            at.servers.eject(&cmd2).unwrap(),
            Some(Eject::Begun { .. })
        ));
        assert_eq!(at.library.sync_ejected_at(at.target).unwrap(), None);

        lib_db
            .execute_batch("DROP TRIGGER fail_device_eject;")
            .unwrap();
        assert_eq!(
            at.servers
                .end_eject(&at.library, cmd2, Some(Eject::Done), Some(12_345))
                .unwrap(),
            Some(Eject::Done)
        );
        assert_eq!(at.library.sync_ejected_at(at.target).unwrap(), Some(12_345));

        // A failing `server.db` update after `library.db` stamped `ejected_at_ms`
        // also leaves `Begun` retryable so a follow-up `end_eject` completes `Done`.
        let srv_dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(FixedClock::at(T0));
        let entropy = Arc::new(CountingEntropy::default());
        let file_servers =
            ServerStore::open(&srv_dir.path().join("server.db"), clock, entropy).unwrap();
        let cmd3 = Command {
            id: Id::from_bytes([0x49; 16]),
            fingerprint: Fingerprint::of("devices.eject", b"eject-server-fail"),
        };
        file_servers
            .begin_eject(cmd3, "devices.eject", boot, 3, vec![at.target])
            .unwrap();
        let srv_db = rusqlite::Connection::open(srv_dir.path().join("server.db")).unwrap();
        srv_db
            .execute_batch(
                "CREATE TRIGGER fail_receipt_update BEFORE UPDATE ON command_receipt \
                 BEGIN SELECT RAISE(ABORT, 'injected receipt failure'); END;",
            )
            .unwrap();
        assert!(
            file_servers
                .end_eject(&at.library, cmd3, Some(Eject::Done), Some(23_456))
                .is_err()
        );
        assert!(matches!(
            file_servers.eject(&cmd3).unwrap(),
            Some(Eject::Begun { .. })
        ));
        assert_eq!(at.library.sync_ejected_at(at.target).unwrap(), Some(23_456));

        srv_db
            .execute_batch("DROP TRIGGER fail_receipt_update;")
            .unwrap();
        assert_eq!(
            file_servers
                .end_eject(&at.library, cmd3, Some(Eject::Done), Some(23_456))
                .unwrap(),
            Some(Eject::Done)
        );
        assert_eq!(at.library.sync_ejected_at(at.target).unwrap(), Some(23_456));
    }
}
