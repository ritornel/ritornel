use std::num::NonZeroU16;
use std::sync::Arc;

use ritornel_contract::{
    DeviceDelivery, DeviceFormat, DeviceKind, DeviceLossyTarget, DeviceNotSent,
    SyncActionKind as Kind, SyncActionReason as Reason,
};
use ritornel_device::{Digest, Expected, ObjectKey, ObjectKeyKind, PlaySource, Signature, Token};
use rusqlite::params;

use crate::Clock;
use crate::sync::{
    DoubtFound, FrozenAction, FrozenRun, Issue, MtpIdentity, NewTarget, OpenRun, PlanRow,
    RowDetail, Settled, StoredProbe, TargetChanges, TargetIdentity, WindowResult,
};
use crate::testing::{CountingEntropy, FixedClock, Scratch};
use crate::transcode::{AudioAsset, Codec, ProjectionKey, Sent, Tags, out_of_band_projection_key};
use crate::{
    CorrectionTargets, CounterEntry, DeviceCounterIngested, DeviceCounterRead, Error, Id,
    LatestCounter, LibraryStore, ServerStore, WriteRequest,
};

const T0: i64 = 1_794_780_000_000;
const HOUR: i64 = 3_600_000;
const ROOT: Token = Token([0x77; 16]);
const TEST_HEART_RATING: u16 = 8;
const TEST_COUNTERS: PlaySource = PlaySource::Counters {
    heart_rating: NonZeroU16::new(TEST_HEART_RATING),
};

fn request() -> WriteRequest {
    WriteRequest {
        method: "test.device_counter",
        command: None,
        client: None,
    }
}

fn id(n: u8) -> Id {
    Id::from_bytes([n; 16])
}

fn expected(n: u8) -> Expected {
    Expected {
        signature: Signature {
            bytes: 12_000 + u64::from(n),
            sampled: Digest([n; 32]),
        },
        digest: Digest([n.wrapping_add(10); 32]),
    }
}

fn probe() -> StoredProbe {
    StoredProbe {
        read_at_ms: T0,
        model: Some("Zune".to_owned()),
        firmware: Some("03.30".to_owned()),
        mode: Some("mtpz".to_owned()),
        logging: ritornel_contract::DeviceLogging::On,
        device_ms: None,
        host_ms: None,
        log_clock: None,
        host_zone: None,
        notes: Vec::new(),
        filesystem: None,
        speed: Some("high".to_owned()),
        cluster_bytes: 1,
        raw: Vec::new(),
    }
}

struct Rig {
    clock: Arc<FixedClock>,
    library: LibraryStore,
    server: Id,
    target: Id,
    appearance: i64,
    appearance_pid: Id,
    second_appearance: i64,
    second_appearance_pid: Id,
    recording_row: i64,
    item: i64,
    revision: i64,
    second_item: i64,
    second_revision: i64,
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

    let (_appearances, items) = ritornel_playback::test_helpers::try_catalog(
        &library,
        server.server_id,
        &ritornel_playback::test_helpers::ALBUM,
    )
    .unwrap();
    let item = items[0];
    let second_item = items[1];
    let info = |item_id: i64| {
        library
            .read(move |connection| {
                let (appearance, appearance_pid, recording_row, revision): (
                    i64,
                    [u8; 16],
                    i64,
                    i64,
                ) = connection.query_row(
                    "SELECT a.track_id, ta.public_uuid,
                            coalesce(sr.successor_id, a.recording_id), si.current_revision_id
                     FROM placement a
                     JOIN track ta ON ta.id = a.track_id
                     LEFT JOIN entity_successor sr ON sr.entity_id = a.recording_id
                     JOIN source_item si ON si.id = a.source_item_id
                     WHERE a.source_item_id = ?1",
                    [item_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )?;
                Ok((
                    appearance,
                    Id::from_bytes(appearance_pid),
                    recording_row,
                    revision,
                ))
            })
            .unwrap()
    };
    let (appearance, appearance_pid, recording_row, revision) = info(item);
    let (second_appearance, second_appearance_pid, _, second_revision) = info(second_item);

    let target = add_zune_target(&library, "ZUNE-SERIAL-001");
    Rig {
        clock,
        library,
        server: server.server_id,
        target,
        appearance,
        appearance_pid,
        second_appearance,
        second_appearance_pid,
        recording_row,
        item,
        revision,
        second_item,
        second_revision,
    }
}

fn add_zune_target(library: &LibraryStore, serial: &str) -> Id {
    library
        .add_sync_target(
            request(),
            NewTarget {
                kind: DeviceKind::Portable,
                family: "zune".to_owned(),
                removable: true,
                name: "Zune 120".to_owned(),
                format: DeviceFormat::Encode {
                    target: DeviceLossyTarget::Mp3 {
                        mode: ritornel_contract::transcode::Mp3::V0,
                    },
                },
                purpose: None,
                cover_px: Some(500),
                layout: "device".to_owned(),
                music_root: String::new(),
                identity: TargetIdentity {
                    mtp: Some(MtpIdentity {
                        serial: serial.to_owned(),
                        usb_vid: 0x045e,
                        usb_pid: 0x0710,
                    }),
                    ..TargetIdentity::default()
                },
            },
        )
        .unwrap()
        .result_json
        .parse()
        .unwrap()
}

#[derive(Clone, Copy)]
struct TrackRef {
    appearance: i64,
    appearance_pid: Id,
    item: i64,
    revision: i64,
}

impl Rig {
    fn first(&self) -> TrackRef {
        TrackRef {
            appearance: self.appearance,
            appearance_pid: self.appearance_pid,
            item: self.item,
            revision: self.revision,
        }
    }

    fn second(&self) -> TrackRef {
        TrackRef {
            appearance: self.second_appearance,
            appearance_pid: self.second_appearance_pid,
            item: self.second_item,
            revision: self.second_revision,
        }
    }

    fn sync_add_item(
        &self,
        run_n: u8,
        adopt: bool,
        track: TrackRef,
        puoid: u128,
        proj: [u8; 32],
        carry: Option<(u32, u16)>,
    ) -> i64 {
        let run = id(run_n);
        self.library
            .open_sync_run(OpenRun {
                run,
                command: id(run_n + 100),
                job: id(run_n + 150),
                target: self.target,
                host: self.server,
                plan_revision: u64::from(run_n),
                begin_again: adopt,
                accept_cut: false,
                skip_retags: false,
            })
            .unwrap();
        let action_id = id(run_n + 50);
        self.library
            .freeze_sync_run(
                run,
                FrozenRun {
                    session: Token([run_n; 16]),
                    inventory: Token([run_n + 1; 16]),
                    inventory_at_ms: self.clock.now_ms(),
                    library_revision: 1,
                    probe: probe(),
                    actions: vec![FrozenAction {
                        row: PlanRow {
                            id: action_id,
                            kind: Kind::Add,
                            reason: Reason::Rule,
                            rule: None,
                            appearance: Some(track.appearance_pid),
                            album: Some(Id::from_bytes([0x04; 16])),
                            path: None,
                            bytes: expected(run_n).signature.bytes,
                            exact: true,
                            state: None,
                            error: None,
                            ended: false,
                            ordinal: 0,
                            detail: RowDetail::default(),
                        },
                        appearance: Some(track.appearance),
                        source: Some((track.item, track.revision)),
                        object: None,
                        key: Some(ProjectionKey::from_bytes(proj)),
                        expect_old: None,
                        left_out: None,
                    }],
                },
            )
            .unwrap();
        if adopt {
            self.library.begin_sync_epoch(run, 1, ROOT).unwrap();
            self.library.sync_set_up(run).unwrap();
        }
        self.library
            .sync_window(
                run,
                ObjectKeyKind::Persistent,
                TEST_COUNTERS,
                Vec::new(),
                vec![Issue {
                    ordinal: 0,
                    expect_new: Some(expected(run_n)),
                    exclude_keys: Vec::new(),
                    carry,
                }],
            )
            .unwrap();
        self.library
            .sync_window(
                run,
                ObjectKeyKind::Persistent,
                TEST_COUNTERS,
                vec![WindowResult {
                    ordinal: 0,
                    settled: Some(Settled::Done { old_remains: false }),
                    written_key: Some(ObjectKey::Persistent(puoid)),
                    failed: None,
                }],
                Vec::new(),
            )
            .unwrap();
        self.library
            .close_sync_run(
                run,
                ritornel_contract::DeviceOutcome::Complete,
                None,
                None,
                None,
            )
            .unwrap();
        self.library
            .sync_recorded(self.target, ObjectKeyKind::Persistent)
            .unwrap()
            .0
            .into_iter()
            .find(|b| b.object_key == ObjectKey::Persistent(puoid))
            .unwrap()
            .object
    }

    fn sync_add(&self, run_n: u8, adopt: bool, puoid: u128, proj: [u8; 32]) -> i64 {
        self.sync_add_item(run_n, adopt, self.first(), puoid, proj, None)
    }

    fn sync_retag(&self, run_n: u8, obj: i64, puoid: u128, proj: [u8; 32]) -> i64 {
        let key = ObjectKey::Persistent(puoid).to_storage();
        let run = id(run_n);
        self.library
            .open_sync_run(OpenRun {
                run,
                command: id(run_n + 100),
                job: id(run_n + 150),
                target: self.target,
                host: self.server,
                plan_revision: u64::from(run_n),
                begin_again: false,
                accept_cut: false,
                skip_retags: false,
            })
            .unwrap();
        self.library
            .freeze_sync_run(
                run,
                FrozenRun {
                    session: Token([run_n; 16]),
                    inventory: Token([run_n + 1; 16]),
                    inventory_at_ms: self.clock.now_ms(),
                    library_revision: 2,
                    probe: probe(),
                    actions: vec![FrozenAction {
                        row: PlanRow {
                            id: id(run_n + 50),
                            kind: Kind::Retag,
                            reason: Reason::Tags,
                            rule: None,
                            appearance: Some(self.appearance_pid),
                            album: Some(Id::from_bytes([0x04; 16])),
                            path: Some(key),
                            bytes: 0,
                            exact: true,
                            state: None,
                            error: None,
                            ended: false,
                            ordinal: 0,
                            detail: RowDetail::default(),
                        },
                        appearance: Some(self.appearance),
                        source: Some((self.item, self.revision)),
                        object: Some(obj),
                        key: Some(ProjectionKey::from_bytes(proj)),
                        expect_old: Some(expected(1).signature),
                        left_out: None,
                    }],
                },
            )
            .unwrap();
        self.library
            .sync_window(
                run,
                ObjectKeyKind::Persistent,
                TEST_COUNTERS,
                Vec::new(),
                vec![Issue {
                    ordinal: 0,
                    expect_new: None,
                    exclude_keys: Vec::new(),
                    carry: None,
                }],
            )
            .unwrap();
        self.library
            .sync_window(
                run,
                ObjectKeyKind::Persistent,
                TEST_COUNTERS,
                vec![WindowResult {
                    ordinal: 0,
                    settled: Some(Settled::Done { old_remains: false }),
                    written_key: Some(ObjectKey::Persistent(puoid)),
                    failed: None,
                }],
                Vec::new(),
            )
            .unwrap();
        self.library
            .close_sync_run(
                run,
                ritornel_contract::DeviceOutcome::Complete,
                None,
                None,
                None,
            )
            .unwrap();
        self.library
            .sync_recorded(self.target, ObjectKeyKind::Persistent)
            .unwrap()
            .0
            .into_iter()
            .find(|b| b.object_key == ObjectKey::Persistent(puoid))
            .unwrap()
            .object
    }

    fn sync_replace(
        &self,
        run_n: u8,
        old_obj: i64,
        source: (i64, i64),
        new_puoid: u128,
        proj: [u8; 32],
        carry: Option<(u32, u16)>,
    ) -> i64 {
        let (item, revision) = source;
        let run = id(run_n);
        let action_id = id(run_n + 50);
        self.library
            .open_sync_run(OpenRun {
                run,
                command: id(run_n + 100),
                job: id(run_n + 150),
                target: self.target,
                host: self.server,
                plan_revision: u64::from(run_n),
                begin_again: false,
                accept_cut: false,
                skip_retags: false,
            })
            .unwrap();
        self.library
            .freeze_sync_run(
                run,
                FrozenRun {
                    session: Token([run_n; 16]),
                    inventory: Token([run_n + 1; 16]),
                    inventory_at_ms: self.clock.now_ms(),
                    library_revision: 3,
                    probe: probe(),
                    actions: vec![FrozenAction {
                        row: PlanRow {
                            id: action_id,
                            kind: Kind::Replace,
                            reason: Reason::Audio,
                            rule: None,
                            appearance: Some(self.appearance_pid),
                            album: Some(Id::from_bytes([0x04; 16])),
                            path: None,
                            bytes: expected(run_n).signature.bytes,
                            exact: true,
                            state: None,
                            error: None,
                            ended: false,
                            ordinal: 0,
                            detail: RowDetail::default(),
                        },
                        appearance: Some(self.appearance),
                        source: Some((item, revision)),
                        object: Some(old_obj),
                        key: Some(ProjectionKey::from_bytes(proj)),
                        expect_old: Some(expected(1).signature),
                        left_out: None,
                    }],
                },
            )
            .unwrap();
        self.library
            .sync_window(
                run,
                ObjectKeyKind::Persistent,
                TEST_COUNTERS,
                Vec::new(),
                vec![Issue {
                    ordinal: 0,
                    expect_new: Some(expected(run_n)),
                    exclude_keys: Vec::new(),
                    carry,
                }],
            )
            .unwrap();
        self.library
            .sync_window(
                run,
                ObjectKeyKind::Persistent,
                TEST_COUNTERS,
                vec![WindowResult {
                    ordinal: 0,
                    settled: Some(Settled::Done { old_remains: false }),
                    written_key: Some(ObjectKey::Persistent(new_puoid)),
                    failed: None,
                }],
                Vec::new(),
            )
            .unwrap();
        self.library
            .close_sync_run(
                run,
                ritornel_contract::DeviceOutcome::Complete,
                None,
                None,
                None,
            )
            .unwrap();
        self.library
            .sync_recorded(self.target, ObjectKeyKind::Persistent)
            .unwrap()
            .0
            .into_iter()
            .find(|b| b.object_key == ObjectKey::Persistent(new_puoid))
            .unwrap()
            .object
    }

    fn ingest(&self, entries: &[CounterEntry]) -> DeviceCounterIngested {
        self.ingest_with_heart(entries, NonZeroU16::new(TEST_HEART_RATING))
    }

    fn ingest_with_heart(
        &self,
        entries: &[CounterEntry],
        heart_rating: Option<NonZeroU16>,
    ) -> DeviceCounterIngested {
        self.library
            .history()
            .ingest_device_counters(&DeviceCounterRead {
                target: self.target,
                host: self.server,
                entries,
                heart_rating,
                run: None,
            })
            .unwrap()
    }

    fn add_replacement_master(&self, provider_key: &str) -> (i64, i64) {
        let item = self.item;
        let recording_row = self.recording_row;
        let appearance = self.appearance;
        let provider_key = provider_key.to_owned();
        self.library
            .write(request(), move |write| {
                let db = write.connection();
                let (src_inst, asset_id): (i64, i64) = db.query_row(
                    "SELECT si.source_instance_id, sr.audio_asset_id
                     FROM source_item si
                     JOIN source_item_revision sr ON sr.id = si.current_revision_id
                     JOIN placement a ON a.source_item_id = si.id
                     WHERE si.id = ?1",
                    [item],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                let pid = write.new_id()?;
                db.execute(
                    "INSERT INTO source_item
                       (public_uuid, source_instance_id, item_kind, provider_key,
                        first_seen_at_ms, rev)
                     VALUES (?1, ?2, 'file', ?3, ?4, ?5)",
                    params![pid.as_bytes(), src_inst, provider_key, T0, write.rev()],
                )?;
                let item_b = db.last_insert_rowid();
                db.execute(
                    "INSERT INTO source_item_revision
                       (source_item_id, revision_no, payload_hash, payload_zstd, audio_asset_id,
                        observed_at_ms, rev)
                     VALUES (?1, 1, ?2, zstd_compress('{}'), ?3, ?4, ?5)",
                    params![item_b, [0x99_u8; 32].as_slice(), asset_id, T0, write.rev()],
                )?;
                let rev_b = db.last_insert_rowid();
                db.execute(
                    "UPDATE source_item SET current_revision_id = ?2, rev = ?3 WHERE id = ?1",
                    params![item_b, rev_b, write.rev()],
                )?;
                db.execute(
                    "INSERT INTO placement (source_item_id, recording_id, track_id, method, rev)
                     VALUES (?1, ?2, ?3, 'new', ?4)",
                    params![item_b, recording_row, appearance, write.rev()],
                )?;
                Ok(serde_json::to_string(&(item_b, rev_b))?)
            })
            .map(|w| serde_json::from_str(&w.result_json).unwrap())
            .unwrap()
    }

    fn count(&self, sql: &str) -> i64 {
        let sql = sql.to_owned();
        self.library
            .read(move |db| Ok(db.query_row(&sql, [], |r| r.get(0))?))
            .unwrap()
    }

    fn is_loved(&self) -> bool {
        self.library
            .said_of(vec![self.recording_row])
            .unwrap()
            .get(&self.recording_row)
            .is_some_and(|said| said.loved)
    }

    fn set_read_plays(&self, on: bool) {
        self.library
            .change_sync_target(
                request(),
                self.target,
                TargetChanges {
                    read_plays: Some(on),
                    ..TargetChanges::default()
                },
            )
            .unwrap();
    }
}

#[test]
fn counter_deltas_idle_narrowing_partial_reads_and_unmanaged_filtering() {
    let at = rig();
    let key1 = ObjectKey::Persistent(0x1111_0001).to_storage();
    let key2 = ObjectKey::Persistent(0x1111_0002).to_storage();
    let unmanaged = ObjectKey::Persistent(0x9999_0001).to_storage();

    at.sync_add(1, true, 0x1111_0001, [0xaa; 32]);
    at.sync_add_item(2, false, at.second(), 0x1111_0002, [0xab; 32], None);
    assert_eq!(at.count("SELECT count(*) FROM device_counter_snapshot"), 2);
    assert_eq!(
        at.library.history().device_connect_by(at.target).unwrap(),
        None
    );

    // At T0 + 1h, only key1 (and an unmanaged MP3) are observed; key2 is omitted
    // from this read. Unmanaged MP3 must never be archived, key1's lower bound
    // advances to T0 + 1h, and key2's lower bound stays at T0.
    at.clock.set(T0 + HOUR);
    let partial = at.ingest(&[
        CounterEntry {
            object_key: key1.clone(),
            play_count: 0,
            rating: 0,
        },
        CounterEntry {
            object_key: unmanaged,
            play_count: 42,
            rating: TEST_HEART_RATING,
        },
    ]);
    assert_eq!(partial, DeviceCounterIngested::default());
    assert_eq!(
        at.count("SELECT count(*) FROM device_read WHERE kind = 'counter'"),
        0
    );
    assert_eq!(at.count("SELECT count(*) FROM device_counter_snapshot"), 2);

    // At T0 + 2h, both tracks increment.
    at.clock.set(T0 + 2 * HOUR);
    let played = at.ingest(&[
        CounterEntry {
            object_key: key1.clone(),
            play_count: 2,
            rating: TEST_HEART_RATING,
        },
        CounterEntry {
            object_key: key2.clone(),
            play_count: 1,
            rating: 0,
        },
    ]);
    assert_eq!(played.plays, 3);
    assert_eq!(played.loves, 1);
    assert!(at.is_loved());

    // Verify per-object windows: key1 narrowed to [T0+1h, T0+2h], key2 stayed [T0, T0+2h].
    let (total, plays) = at
        .library
        .history()
        .device_plays(at.target, None, 0, 10)
        .unwrap();
    assert_eq!(total, 3);
    let title1 = ritornel_playback::test_helpers::ALBUM[0].title;
    let title2 = ritornel_playback::test_helpers::ALBUM[1].title;
    let key1_plays: Vec<_> = plays
        .iter()
        .filter(|p| p.title.as_deref() == Some(title1))
        .collect();
    let key2_plays: Vec<_> = plays
        .iter()
        .filter(|p| p.title.as_deref() == Some(title2))
        .collect();
    assert_eq!(key1_plays.len(), 2);
    assert_eq!(key2_plays.len(), 1);
    for play in key1_plays {
        assert_eq!(play.at_ms, None);
        assert_eq!(play.not_before_ms, Some(T0 + HOUR));
        assert_eq!(play.not_after_ms, Some(T0 + 2 * HOUR));
        assert_eq!(
            play.delivery,
            DeviceDelivery::NotSent {
                why: DeviceNotSent::Undated
            }
        );
    }
    assert_eq!(key2_plays[0].not_before_ms, Some(T0));
    assert_eq!(key2_plays[0].not_after_ms, Some(T0 + 2 * HOUR));

    // Re-reading identical values is a no-op.
    at.clock.set(T0 + 3 * HOUR);
    let repeat = at.ingest(&[
        CounterEntry {
            object_key: key1,
            play_count: 2,
            rating: TEST_HEART_RATING,
        },
        CounterEntry {
            object_key: key2,
            play_count: 1,
            rating: 0,
        },
    ]);
    assert_eq!(repeat, DeviceCounterIngested::default());
    assert_eq!(at.count("SELECT count(*) FROM listener_rating"), 1);
}

#[test]
fn implausible_counter_delta_archives_snapshot_without_phantom_plays() {
    let at = rig();
    let key1 = ObjectKey::Persistent(0x1111_0001).to_storage();
    at.sync_add(1, true, 0x1111_0001, [0xaa; 32]);

    at.clock.set(T0 + HOUR);
    let corrupt = at.ingest(&[CounterEntry {
        object_key: key1.clone(),
        play_count: u32::MAX,
        rating: 0,
    }]);
    assert_eq!(corrupt.plays, 0);
    assert_eq!(corrupt.implausible_deltas, 1);
    assert_eq!(at.count("SELECT count(*) FROM history_observation"), 0);
    assert_eq!(
        at.library
            .history()
            .latest_device_counter(at.target, &key1)
            .unwrap(),
        Some(LatestCounter {
            play_count: u32::MAX,
            rating: 0,
        })
    );

    // Subsequent identical read is a no-op (doesn't loop).
    at.clock.set(T0 + 2 * HOUR);
    let again = at.ingest(&[CounterEntry {
        object_key: key1,
        play_count: u32::MAX,
        rating: 0,
    }]);
    assert_eq!(again, DeviceCounterIngested::default());
}

#[test]
fn counter_reset_archives_baseline_without_emitting_plays_or_clearing_loves() {
    let at = rig();
    let key1 = ObjectKey::Persistent(0x1111_0001).to_storage();
    at.sync_add(1, true, 0x1111_0001, [0xaa; 32]);

    at.clock.set(T0 + HOUR);
    let first = at.ingest(&[CounterEntry {
        object_key: key1.clone(),
        play_count: 7,
        rating: TEST_HEART_RATING,
    }]);
    assert_eq!(first.plays, 7);
    assert_eq!(first.loves, 1);
    assert!(at.is_loved());

    // Device database resets to (0, 0): zero plays emitted AND existing love is NOT erased.
    at.clock.set(T0 + 2 * HOUR);
    let reset = at.ingest(&[CounterEntry {
        object_key: key1.clone(),
        play_count: 0,
        rating: 0,
    }]);
    assert_eq!(reset.plays, 0);
    assert_eq!(reset.loves, 0);
    assert!(at.is_loved());
    assert_eq!(
        at.library
            .history()
            .latest_device_counter(at.target, &key1)
            .unwrap(),
        Some(LatestCounter {
            play_count: 0,
            rating: 0,
        })
    );

    // Climbing from the reset baseline (0 -> 2) emits 2 plays.
    at.clock.set(T0 + 3 * HOUR);
    let after = at.ingest(&[CounterEntry {
        object_key: key1.clone(),
        play_count: 2,
        rating: TEST_HEART_RATING,
    }]);
    assert_eq!(after.plays, 2);

    // Explicit broken heart (rating = 3) with non-decreasing play count clears love.
    at.clock.set(T0 + 4 * HOUR);
    let broken = at.ingest(&[CounterEntry {
        object_key: key1.clone(),
        play_count: 2,
        rating: 3,
    }]);
    assert_eq!(broken.loves, 1);
    assert!(!at.is_loved());

    // Moving from broken heart (3) to unrated (0) archives raw 0 without another clear row.
    at.clock.set(T0 + 5 * HOUR);
    let unrated = at.ingest(&[CounterEntry {
        object_key: key1,
        play_count: 2,
        rating: 0,
    }]);
    assert_eq!(unrated.loves, 0);
}

#[test]
fn unheart_clears_love_after_master_switch_on_replace() {
    let at = rig();
    // Create a second source_item bound to the exact same canonical recording
    // (simulating a FLAC master arriving to replace an earlier master on the same appearance).
    let (item_b, rev_b) = at.add_replacement_master("replacement-flac.flac");

    // 1. Add object from item A, heart it on Zune -> love recorded on item A.
    let key1 = ObjectKey::Persistent(0x1111_0001).to_storage();
    let obj1 = at.sync_add(1, true, 0x1111_0001, [0xaa; 32]);
    at.clock.set(T0 + HOUR);
    at.ingest(&[CounterEntry {
        object_key: key1,
        play_count: 2,
        rating: TEST_HEART_RATING,
    }]);
    assert!(at.is_loved());

    // 2. Replace object with item B carrying (2, 8).
    at.clock.set(T0 + 2 * HOUR);
    let key2 = ObjectKey::Persistent(0x2222_0002).to_storage();
    at.sync_replace(
        2,
        obj1,
        (item_b, rev_b),
        0x2222_0002,
        [0xbb; 32],
        Some((2, TEST_HEART_RATING)),
    );
    assert!(at.is_loved());

    // 3. Un-heart on Zune -> clears item A's outstanding love so recording is no longer loved!
    at.clock.set(T0 + 3 * HOUR);
    let cleared = at.ingest(&[CounterEntry {
        object_key: key2,
        play_count: 2,
        rating: 0,
    }]);
    assert_eq!(cleared.loves, 1);
    assert!(!at.is_loved());
}

#[test]
fn unheart_refreshes_rebound_predecessor_recording_and_advances_history_input_revision() {
    let at = rig();
    let (item_b, rev_b) = at.add_replacement_master("replacement-flac.flac");
    let second_item = at.second_item;
    let second_appearance = at.second_appearance;
    let history_input_rev = || {
        at.library
            .read(|conn| {
                Ok(conn.query_row(
                    "SELECT history_input_revision FROM library_meta WHERE id = 1",
                    [],
                    |r| r.get::<_, i64>(0),
                )?)
            })
            .unwrap()
    };

    // 1. Add object from item A, heart it on Zune -> love recorded on item A,
    //    and `history_input_revision` advances even without a play delta.
    let key1 = ObjectKey::Persistent(0x1111_0001).to_storage();
    let obj1 = at.sync_add(1, true, 0x1111_0001, [0xaa; 32]);
    let rev_before_heart = history_input_rev();
    at.clock.set(T0 + HOUR);
    let hearted = at.ingest(&[CounterEntry {
        object_key: key1,
        play_count: 0,
        rating: TEST_HEART_RATING,
    }]);
    assert_eq!((hearted.plays, hearted.loves), (0, 1));
    let rev_after_heart = history_input_rev();
    assert!(rev_after_heart > rev_before_heart);

    // 2. Replace object with item B carrying (0, 8).
    at.clock.set(T0 + 2 * HOUR);
    let key2 = ObjectKey::Persistent(0x2222_0002).to_storage();
    at.sync_replace(
        2,
        obj1,
        (item_b, rev_b),
        0x2222_0002,
        [0xbb; 32],
        Some((0, TEST_HEART_RATING)),
    );

    // 3. Rebind predecessor item A to a different recording (`second_rec`) and
    //    sync derived history so `second_rec` starts loved from item A's heart.
    let item_a = at.item;
    let second_rec: i64 = at
        .library
        .write(request(), move |write| {
            let conn = write.connection();
            let rec: i64 = conn.query_row(
                "SELECT recording_id FROM placement WHERE source_item_id = ?1",
                [second_item],
                |r| r.get(0),
            )?;
            conn.execute(
                "UPDATE placement SET recording_id = ?1, track_id = ?2, rev = ?3
                 WHERE source_item_id = ?4",
                params![rec, second_appearance, write.rev(), item_a],
            )?;
            Ok(rec.to_string())
        })
        .unwrap()
        .result_json
        .parse()
        .unwrap();
    ritornel_history::test_helpers::rebuild_history_by(
        &at.library.history(),
        request(),
        false,
        ritornel_domain::history::PlayRule::CURRENT,
        |_| String::new(),
    )
    .unwrap();
    let loved_before: bool = at
        .library
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT loved FROM listener_recording_state WHERE recording_id = ?1",
                [second_rec],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert!(loved_before);

    // 4. Unheart object 2 with zero play delta -> clears predecessor item A,
    //    resets `second_rec`'s `loved` to 0, and advances `history_input_revision`.
    let rev_before_clear = history_input_rev();
    at.clock.set(T0 + 3 * HOUR);
    let cleared = at.ingest(&[CounterEntry {
        object_key: key2,
        play_count: 0,
        rating: 0,
    }]);
    assert_eq!((cleared.plays, cleared.loves), (0, 1));
    assert!(history_input_rev() > rev_before_clear);
    let loved_after: bool = at
        .library
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT loved FROM listener_recording_state WHERE recording_id = ?1",
                [second_rec],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert!(!loved_after);
}

#[test]
fn retag_and_replace_behave_consistently_when_read_plays_starts_off() {
    let at = rig();
    at.set_read_plays(false);

    // Add track 1 at T0, retag it at T0 + 1h; add track 2 at T0 and replace it at T0 + 1h carrying (3, 8).
    // With read_plays off and no endpoint yet, neither seeds a snapshot.
    let key1 = ObjectKey::Persistent(0x1111_0001).to_storage();
    let obj1 = at.sync_add(1, true, 0x1111_0001, [0xaa; 32]);
    let obj2 = at.sync_add_item(2, false, at.second(), 0x1111_0002, [0xab; 32], None);
    at.clock.set(T0 + HOUR);
    at.sync_retag(3, obj1, 0x1111_0001, [0xac; 32]);
    let key2_new = ObjectKey::Persistent(0x2222_0002).to_storage();
    at.sync_replace(
        4,
        obj2,
        (at.second_item, at.second_revision),
        0x2222_0002,
        [0xad; 32],
        Some((3, TEST_HEART_RATING)),
    );
    assert_eq!(
        at.count(
            "SELECT count(*) FROM device_object new JOIN device_object old
         ON old.id = new.replaces_object_id WHERE old.ended_at_ms = new.written_at_ms"
        ),
        2
    );
    assert_eq!(at.count("SELECT count(*) FROM device_counter_snapshot"), 0);

    // Enable read_plays at T0 + 2h and read both tracks:
    // - Track 1 gets [T0, T0 + 2h] (earliest contiguous lifetime before retag, NOT T0 + 1h!).
    // - Track 2 also imports its 3 pre-existing plays consistently.
    at.set_read_plays(true);
    at.clock.set(T0 + 2 * HOUR);
    let done = at.ingest(&[
        CounterEntry {
            object_key: key1.clone(),
            play_count: 2,
            rating: 0,
        },
        CounterEntry {
            object_key: key2_new,
            play_count: 3,
            rating: TEST_HEART_RATING,
        },
    ]);
    assert_eq!(done.plays, 5);
    assert_eq!(done.loves, 1);

    let (_, plays) = at
        .library
        .history()
        .device_plays(at.target, None, 0, 10)
        .unwrap();
    let title1 = ritornel_playback::test_helpers::ALBUM[0].title;
    let key1_plays: Vec<_> = plays
        .iter()
        .filter(|p| p.title.as_deref() == Some(title1))
        .collect();
    assert_eq!(key1_plays.len(), 2);
    for play in key1_plays {
        assert_eq!(play.not_before_ms, Some(T0));
        assert_eq!(play.not_after_ms, Some(T0 + 2 * HOUR));
    }
}

#[test]
fn delete_first_replace_old_gone_preserves_pending_replace_carry_for_retry_add() {
    let at = rig();
    let obj1 = at.sync_add(1, true, 0x1111_0001, [0xaa; 32]);
    assert_eq!(
        at.library
            .pending_replace_carry(at.target, at.appearance_pid)
            .unwrap(),
        None
    );

    // Issue a Replace carrying (5, 8), then cut off after deleting the old object
    // (Settled::OldGone: neither old nor new exists on device).
    let run_replace = id(2);
    let action_id = id(52);
    at.library
        .open_sync_run(OpenRun {
            run: run_replace,
            command: id(102),
            job: id(152),
            target: at.target,
            host: at.server,
            plan_revision: 2,
            begin_again: false,
            accept_cut: false,
            skip_retags: false,
        })
        .unwrap();
    at.library
        .freeze_sync_run(
            run_replace,
            FrozenRun {
                session: Token([2; 16]),
                inventory: Token([3; 16]),
                inventory_at_ms: T0 + HOUR,
                library_revision: 2,
                probe: probe(),
                actions: vec![FrozenAction {
                    row: PlanRow {
                        id: action_id,
                        kind: Kind::Replace,
                        reason: Reason::Audio,
                        rule: None,
                        appearance: Some(at.appearance_pid),
                        album: Some(Id::from_bytes([0x04; 16])),
                        path: None,
                        bytes: expected(2).signature.bytes,
                        exact: true,
                        state: None,
                        error: None,
                        ended: false,
                        ordinal: 0,
                        detail: RowDetail::default(),
                    },
                    appearance: Some(at.appearance),
                    source: Some((at.item, at.revision)),
                    object: Some(obj1),
                    key: Some(ProjectionKey::from_bytes([0xbb; 32])),
                    expect_old: Some(expected(1).signature),
                    left_out: None,
                }],
            },
        )
        .unwrap();
    at.library
        .sync_window(
            run_replace,
            ObjectKeyKind::Persistent,
            TEST_COUNTERS,
            Vec::new(),
            vec![Issue {
                ordinal: 0,
                expect_new: Some(expected(2)),
                exclude_keys: Vec::new(),
                carry: Some((5, TEST_HEART_RATING)),
            }],
        )
        .unwrap();
    at.library
        .close_sync_run(
            run_replace,
            ritornel_contract::DeviceOutcome::CutOff,
            None,
            None,
            None,
        )
        .unwrap();

    let doubts = at
        .library
        .sync_in_doubt(at.target, ObjectKeyKind::Persistent)
        .unwrap();
    assert_eq!(doubts.len(), 1);
    at.library
        .sync_settle(
            at.target,
            ObjectKeyKind::Persistent,
            TEST_COUNTERS,
            vec![DoubtFound {
                row: doubts[0].row,
                new: None,
                metadata_unverified: false,
                old: None,
            }],
        )
        .unwrap();

    // Pending replace carry is now available for the retry Add!
    assert_eq!(
        at.library
            .pending_replace_carry(at.target, at.appearance_pid)
            .unwrap(),
        Some((5, TEST_HEART_RATING))
    );

    // An unissued failed retry Add (e.g. prepare/cover failure via `left_out`,
    // leaving `issued_at_ms IS NULL` and NULL carry) must NOT erase the pending
    // carry from the earlier OldGone Replace!
    let run_prep_fail = id(4);
    let action_fail_id = id(54);
    at.library
        .open_sync_run(OpenRun {
            run: run_prep_fail,
            command: id(104),
            job: id(154),
            target: at.target,
            host: at.server,
            plan_revision: 3,
            begin_again: false,
            accept_cut: false,
            skip_retags: false,
        })
        .unwrap();
    at.library
        .freeze_sync_run(
            run_prep_fail,
            FrozenRun {
                session: Token([4; 16]),
                inventory: Token([5; 16]),
                inventory_at_ms: T0 + 2 * HOUR,
                library_revision: 3,
                probe: probe(),
                actions: vec![FrozenAction {
                    row: PlanRow {
                        id: action_fail_id,
                        kind: Kind::Add,
                        reason: Reason::Rule,
                        rule: None,
                        appearance: Some(at.appearance_pid),
                        album: Some(Id::from_bytes([0x04; 16])),
                        path: None,
                        bytes: expected(2).signature.bytes,
                        exact: true,
                        state: None,
                        error: None,
                        ended: false,
                        ordinal: 0,
                        detail: RowDetail::default(),
                    },
                    appearance: Some(at.appearance),
                    source: Some((at.item, at.revision)),
                    object: None,
                    key: Some(ProjectionKey::from_bytes([0xbb; 32])),
                    expect_old: None,
                    left_out: None,
                }],
            },
        )
        .unwrap();
    at.library
        .sync_window(
            run_prep_fail,
            ObjectKeyKind::Persistent,
            TEST_COUNTERS,
            vec![WindowResult {
                ordinal: 0,
                settled: None,
                written_key: None,
                failed: Some((
                    "failed",
                    ritornel_contract::SyncActionErrorCode::PrepareFailed,
                    Some("transient encode failure".to_owned()),
                )),
            }],
            Vec::new(),
        )
        .unwrap();
    at.library
        .close_sync_run(
            run_prep_fail,
            ritornel_contract::DeviceOutcome::FailedInPart,
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        at.library
            .pending_replace_carry(at.target, at.appearance_pid)
            .unwrap(),
        Some((5, TEST_HEART_RATING)),
        "unissued preparation failure on retry Add must keep pending replace carry"
    );

    // Once the retry Add succeeds with that carry, pending_replace_carry clears
    // and the seeded snapshot starts at (5, 8).
    let key2 = ObjectKey::Persistent(0x2222_0002).to_storage();
    at.sync_add_item(
        3,
        false,
        at.first(),
        0x2222_0002,
        [0xbb; 32],
        Some((5, TEST_HEART_RATING)),
    );
    assert_eq!(
        at.library
            .pending_replace_carry(at.target, at.appearance_pid)
            .unwrap(),
        None
    );
    assert_eq!(
        at.library
            .history()
            .latest_device_counter(at.target, &key2)
            .unwrap(),
        Some(LatestCounter {
            play_count: 5,
            rating: TEST_HEART_RATING,
        })
    );
}

#[test]
fn counter_export_v5_rebuild_corrections_and_out_of_band_album_key() {
    let at = rig();
    let key1 = ObjectKey::Persistent(0x1111_0001).to_storage();
    at.sync_add(1, true, 0x1111_0001, [0xaa; 32]);
    at.clock.set(T0 + HOUR);
    assert_eq!(
        at.ingest(&[CounterEntry {
            object_key: key1,
            play_count: 3,
            rating: 0,
        }])
        .plays,
        3
    );

    // Open-window set_recording correction works on counter plays.
    let endpoint_pid: Id = at
        .library
        .read(|db| {
            let bytes: [u8; 16] = db.query_row(
                "SELECT e.public_uuid FROM history_endpoint e
                 JOIN device t ON t.endpoint_id = e.id
                 WHERE t.public_uuid = ?1",
                [at.target.as_bytes()],
                |r| r.get(0),
            )?;
            Ok(Id::from_bytes(bytes))
        })
        .unwrap();
    at.library
        .history()
        .set_observation_recording(
            request(),
            CorrectionTargets::Window {
                endpoint: endpoint_pid,
                from_ms: None,
                to_ms: None,
                source_item: None,
            },
            None,
            None,
            Some("test unbind".to_owned()),
        )
        .unwrap();
    assert_eq!(
        at.count("SELECT count(*) FROM play_event WHERE recording_id IS NULL"),
        3
    );

    // Export writes EXPORT_VERSION 5 with deviceCounter observations.
    let out = Scratch::new();
    let exported = at
        .library
        .history()
        .export_record(out.path(), T0 + 2 * HOUR)
        .unwrap();
    assert_eq!(exported.plays, 3);
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.path().join("manifest.json")).unwrap())
            .unwrap();
    assert_eq!(manifest["version"], crate::EXPORT_VERSION);
    let obs_text = std::fs::read_to_string(out.path().join("observations.jsonl")).unwrap();
    let counter_obs: Vec<serde_json::Value> = obs_text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .filter(|v: &serde_json::Value| v.get("deviceCounter").is_some())
        .collect();
    assert_eq!(counter_obs.len(), 3);
    assert!(counter_obs[0]["deviceCounter"]["notBefore"].is_string());
    assert!(counter_obs[0]["deviceCounter"]["notAfter"].is_string());

    // Full rebuild matches incremental derivation identically.
    let diff = at
        .library
        .history()
        .rebuild_history(request(), true, |rebuilt| {
            format!("{}:{}:{}", rebuilt.before, rebuilt.after, rebuilt.changed)
        })
        .unwrap();
    assert_eq!(diff, "3:3:0");

    // Out-of-band projection key changes its tags part when canonical album ID changes.
    let asset = AudioAsset {
        scheme: 1,
        hash: blake3::hash(b"audio"),
    };
    let tags = Tags {
        title: Some("Song".to_owned()),
        album: Some("Same Title".to_owned()),
        ..Tags::default()
    };
    let k_a = out_of_band_projection_key(asset, Sent::AsIs(Codec::Mp3), &tags, None, Some(id(1)))
        .unwrap();
    let k_b = out_of_band_projection_key(asset, Sent::AsIs(Codec::Mp3), &tags, None, Some(id(2)))
        .unwrap();
    assert_eq!(
        k_b.changed_since(&k_a),
        Some(crate::transcode::Changed::Tags)
    );
}

#[test]
fn device_reset_preserves_love_on_zero_play_hearted_track_while_manual_unheart_clears() {
    let at = rig();
    let key1 = ObjectKey::Persistent(0x1111_0001).to_storage();
    let key2 = ObjectKey::Persistent(0x1111_0002).to_storage();
    at.sync_add_item(1, true, at.first(), 0x1111_0001, [0xaa; 32], None);
    at.sync_add_item(2, false, at.second(), 0x1111_0002, [0xbb; 32], None);

    // Track 1 has 4 plays + heart; Track 2 has 0 plays + heart.
    at.clock.set(T0 + HOUR);
    let first = at.ingest(&[
        CounterEntry {
            object_key: key1.clone(),
            play_count: 4,
            rating: TEST_HEART_RATING,
        },
        CounterEntry {
            object_key: key2.clone(),
            play_count: 0,
            rating: TEST_HEART_RATING,
        },
    ]);
    assert_eq!(first.plays, 4);
    assert_eq!(first.loves, 2);

    // Whole-device DB reset wipes both tracks to (0, 0). Even though Track 2's
    // play_count stayed 0 -> 0, Track 1 decreased 4 -> 0 in the same read so
    // Track 2's love MUST NOT be cleared!
    at.clock.set(T0 + 2 * HOUR);
    let reset = at.ingest(&[
        CounterEntry {
            object_key: key1.clone(),
            play_count: 0,
            rating: 0,
        },
        CounterEntry {
            object_key: key2.clone(),
            play_count: 0,
            rating: 0,
        },
    ]);
    assert_eq!(reset.plays, 0);
    assert_eq!(reset.loves, 0);
    let second_item = at.second_item;
    let second_loved: bool = at
        .library
        .read(move |db| {
            let cleared: bool = db.query_row(
                "SELECT cleared FROM listener_rating
                 WHERE source_item_id = ?1 AND kind = 'love'
                 ORDER BY id DESC LIMIT 1",
                [second_item],
                |r| r.get(0),
            )?;
            Ok(!cleared)
        })
        .unwrap();
    assert!(
        second_loved,
        "zero-play hearted track must keep its love when another track shows a device reset"
    );

    // Re-heart Track 2 at 0 plays, then manually unheart it with no counter
    // decreases anywhere on the device: now its love IS cleared.
    at.clock.set(T0 + 3 * HOUR);
    assert_eq!(
        at.ingest(&[
            CounterEntry {
                object_key: key1.clone(),
                play_count: 0,
                rating: 0,
            },
            CounterEntry {
                object_key: key2.clone(),
                play_count: 0,
                rating: TEST_HEART_RATING,
            },
        ])
        .loves,
        1
    );
    at.clock.set(T0 + 4 * HOUR);
    assert_eq!(
        at.ingest(&[
            CounterEntry {
                object_key: key1,
                play_count: 0,
                rating: 0,
            },
            CounterEntry {
                object_key: key2,
                play_count: 0,
                rating: 0,
            },
        ])
        .loves,
        1
    );
    let second_loved_after: bool = at
        .library
        .read(move |db| {
            let cleared: bool = db.query_row(
                "SELECT cleared FROM listener_rating
                 WHERE source_item_id = ?1 AND kind = 'love'
                 ORDER BY id DESC LIMIT 1",
                [second_item],
                |r| r.get(0),
            )?;
            Ok(!cleared)
        })
        .unwrap();
    assert!(!second_loved_after);
}

#[test]
fn unhearting_one_appearance_does_not_clear_love_on_separate_removed_appearance_of_same_recording()
{
    let at = rig();
    // Point second_item's assignment at the SAME canonical recording as item 1,
    // modelling an album appearance + a separate compilation appearance of the
    // same song.
    let (recording_row, first_item, second_item) = (at.recording_row, at.item, at.second_item);
    at.library
        .write(request(), move |write| {
            let db = write.connection();
            let second_rec: i64 = db.query_row(
                "SELECT recording_id FROM placement
                 WHERE source_item_id = ?1",
                [second_item],
                |r| r.get(0),
            )?;
            db.execute(
                "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                 VALUES (?3, 'recording', ?1, ?2)",
                params![recording_row, write.rev(), second_rec],
            )?;
            Ok(String::new())
        })
        .unwrap();

    let key1 = ObjectKey::Persistent(0x1111_0001).to_storage();
    let key2 = ObjectKey::Persistent(0x1111_0002).to_storage();
    at.sync_add_item(1, true, at.first(), 0x1111_0001, [0xaa; 32], None);
    let obj2 = at.sync_add_item(2, false, at.second(), 0x1111_0002, [0xbb; 32], None);

    // Heart both independent copies on the device.
    at.clock.set(T0 + HOUR);
    let loved = at.ingest(&[
        CounterEntry {
            object_key: key1.clone(),
            play_count: 1,
            rating: TEST_HEART_RATING,
        },
        CounterEntry {
            object_key: key2,
            play_count: 1,
            rating: TEST_HEART_RATING,
        },
    ]);
    assert_eq!(loved.loves, 2);

    // Remove the second appearance from the device (`end_reason = 'removed'`).
    at.library
        .write(request(), move |write| {
            write.connection().execute(
                "UPDATE device_object SET ended_at_ms = ?2, end_reason = 'removed', rev = ?3
                 WHERE id = ?1",
                params![obj2, T0 + 2 * HOUR, write.rev()],
            )?;
            Ok(String::new())
        })
        .unwrap();

    // Unheart the first appearance on the device: ONLY item 1's love is cleared,
    // never the separate removed appearance's love!
    at.clock.set(T0 + 3 * HOUR);
    let cleared = at.ingest(&[CounterEntry {
        object_key: key1,
        play_count: 1,
        rating: 0,
    }]);
    assert_eq!(cleared.loves, 1);

    let (item1_cleared, item2_cleared): (bool, bool) = at
        .library
        .read(move |db| {
            let c1: bool = db.query_row(
                "SELECT cleared FROM listener_rating
                 WHERE source_item_id = ?1 AND kind = 'love'
                 ORDER BY id DESC LIMIT 1",
                [first_item],
                |r| r.get(0),
            )?;
            let c2: bool = db.query_row(
                "SELECT cleared FROM listener_rating
                 WHERE source_item_id = ?1 AND kind = 'love'
                 ORDER BY id DESC LIMIT 1",
                [second_item],
                |r| r.get(0),
            )?;
            Ok((c1, c2))
        })
        .unwrap();
    assert!(item1_cleared, "unhearted appearance's love must be cleared");
    assert!(
        !item2_cleared,
        "separate removed appearance's love must remain intact"
    );
}

#[test]
fn migration_0013_triggers_reject_mismatched_object_key_endpoint_or_source_item() {
    let at = rig();
    let key1 = ObjectKey::Persistent(0x1111_0001).to_storage();
    let obj1 = at.sync_add(1, true, 0x1111_0001, [0xaa; 32]);
    at.clock.set(T0 + HOUR);
    assert_eq!(
        at.ingest(&[CounterEntry {
            object_key: key1.clone(),
            play_count: 1,
            rating: 0,
        }])
        .plays,
        1
    );

    let (endpoint_id, read_id, snapshot_id, listener_id): (i64, i64, i64, i64) = at
        .library
        .read(|db| {
            Ok(db.query_row(
                "SELECT s.endpoint_id, s.read_id, s.id, (SELECT min(id) FROM listener)
                 FROM device_counter_snapshot s
                 WHERE s.read_id IS NOT NULL
                 ORDER BY s.id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?)
        })
        .unwrap();

    // 1. Snapshot naming a wrong object_key for device_object_id is rejected.
    let bad_key = at.library.write(request(), move |write| {
        write.connection().execute(
            "INSERT INTO device_counter_snapshot
               (endpoint_id, read_id, device_object_id, object_key, kind, at_ms,
                play_count, rating, rev)
             VALUES (?1, NULL, ?2, 'wrong-key', 'written', ?3, 0, 0, ?4)",
            params![endpoint_id, obj1, T0 + 2 * HOUR, write.rev()],
        )?;
        Ok(String::new())
    });
    assert!(bad_key.is_err());

    // 2. The observation and its device object must name the same source item.
    let wrong_source_item = at.second_item;
    let bad_source = at.library.write(request(), move |write| {
        let connection = write.connection();
        connection.execute(
            "INSERT INTO history_observation
               (public_uuid, endpoint_id, external_key, kind, source_item_id, listener_id,
                captured_at_ms, received_at_ms, zone_basis, device_read_id,
                device_object_id, record_version, record, ingested_at_revision, rev)
             VALUES (randomblob(16), ?1, ?2, 'device_counter', ?3, ?4, ?5, ?5, 'none', ?6, ?7,
                     1, ?8, ?9, ?9)",
            params![
                endpoint_id,
                b"bad-source-key".as_slice(),
                wrong_source_item, // wrong source_item_id for obj1!
                listener_id,
                T0 + 2 * HOUR,
                read_id,
                obj1,
                serde_json::json!({
                    "readId": read_id,
                    "snapshotId": snapshot_id,
                    "objectKey": key1,
                })
                .to_string(),
                write.rev(),
            ],
        )?;
        Ok(String::new())
    });
    assert!(
        bad_source.is_err(),
        "a counter play must be of its device object's source item"
    );
}

#[test]
fn heart_rating_policy_respects_none_and_custom_driver_values() {
    let at = rig();
    let key1 = ObjectKey::Persistent(0x1111_0001).to_storage();
    let obj1 = at.sync_add(1, true, 0x1111_0001, [0xaa; 32]);

    // When a driver reports `heart_rating: None`, raw ratings are archived
    // verbatim and play deltas are recorded, but no `listener_rating` rows are
    // ever written.
    at.clock.set(T0 + HOUR);
    let none_read = at.ingest_with_heart(
        &[CounterEntry {
            object_key: key1.clone(),
            play_count: 2,
            rating: 8,
        }],
        None,
    );
    assert_eq!(none_read.plays, 2);
    assert_eq!(none_read.loves, 0);
    assert!(!at.is_loved());
    assert_eq!(at.count("SELECT count(*) FROM listener_rating"), 0);
    assert_eq!(
        at.library
            .history()
            .latest_device_counter(at.target, &key1)
            .unwrap(),
        Some(LatestCounter {
            play_count: 2,
            rating: 8,
        })
    );

    // Changing raw rating again with `heart_rating: None` archives the new
    // rating without writing love or clear rows.
    at.clock.set(T0 + 2 * HOUR);
    let none_read2 = at.ingest_with_heart(
        &[CounterEntry {
            object_key: key1.clone(),
            play_count: 2,
            rating: 99,
        }],
        None,
    );
    assert_eq!(none_read2.plays, 0);
    assert_eq!(none_read2.loves, 0);
    assert_eq!(at.count("SELECT count(*) FROM listener_rating"), 0);
    assert_eq!(
        at.library
            .history()
            .latest_device_counter(at.target, &key1)
            .unwrap(),
        Some(LatestCounter {
            play_count: 2,
            rating: 99,
        })
    );

    // A driver declaring a custom heart value (e.g. `Some(5)` rather than `8`)
    // loves only on `5`, carries `5` across a master-switching replace, and
    // clears the predecessor master's love through `love_lineage_items` on
    // leaving `5`.
    let (item_b, rev_b) = at.add_replacement_master("replacement-custom-heart.flac");
    at.clock.set(T0 + 3 * HOUR);
    let custom_love = at.ingest_with_heart(
        &[CounterEntry {
            object_key: key1,
            play_count: 2,
            rating: 5,
        }],
        NonZeroU16::new(5),
    );
    assert_eq!(custom_love.loves, 1);
    assert!(at.is_loved());

    // Carry rating `5` across a replace to a different master (`item_b`) and
    // verify unhearting (`5 -> 8`, where `8` is NOT heart for this driver)
    // clears `at.item`'s love so the recording is no longer loved.
    at.clock.set(T0 + 4 * HOUR);
    let key2 = ObjectKey::Persistent(0x2222_0002).to_storage();
    at.sync_replace(
        2,
        obj1,
        (item_b, rev_b),
        0x2222_0002,
        [0xbb; 32],
        Some((2, 5)),
    );
    assert!(at.is_loved());
    at.clock.set(T0 + 5 * HOUR);
    let custom_unlove = at.ingest_with_heart(
        &[CounterEntry {
            object_key: key2,
            play_count: 2,
            rating: 8,
        }],
        NonZeroU16::new(5),
    );
    assert_eq!(custom_unlove.loves, 1);
    assert!(!at.is_loved());
}

#[test]
fn counter_ingest_records_plays_read_on_open_sync_run_and_rejects_closed_run() {
    let at = rig();
    let puoid = 0x3333_0001_u128;
    let key = ObjectKey::Persistent(puoid).to_storage();
    at.sync_add(1, true, puoid, [0xaa; 32]);

    let run = id(9);
    at.library
        .open_sync_run(OpenRun {
            run,
            command: id(109),
            job: id(159),
            target: at.target,
            host: at.server,
            plan_revision: 2,
            begin_again: false,
            accept_cut: false,
            skip_retags: false,
        })
        .unwrap();

    at.clock.set(T0 + HOUR);
    let done = at
        .library
        .history()
        .ingest_device_counters(&DeviceCounterRead {
            target: at.target,
            host: at.server,
            entries: &[CounterEntry {
                object_key: key.clone(),
                play_count: 3,
                rating: 0,
            }],
            heart_rating: NonZeroU16::new(TEST_HEART_RATING),
            run: Some(run),
        })
        .unwrap();
    assert_eq!(done.plays, 3);
    let recorded: i64 = at
        .library
        .read(move |db| {
            Ok(db.query_row(
                "SELECT plays_read FROM sync_run WHERE public_uuid = ?1",
                [run.as_bytes()],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(recorded, 3);

    // Loves-only read (`plays == 0`) with an open run succeeds without touching `plays_read`.
    at.clock.set(T0 + 2 * HOUR);
    let love_only = at
        .library
        .history()
        .ingest_device_counters(&DeviceCounterRead {
            target: at.target,
            host: at.server,
            entries: &[CounterEntry {
                object_key: key.clone(),
                play_count: 3,
                rating: TEST_HEART_RATING,
            }],
            heart_rating: NonZeroU16::new(TEST_HEART_RATING),
            run: Some(run),
        })
        .unwrap();
    assert_eq!(love_only.plays, 0);
    assert_eq!(love_only.loves, 1);
    assert!(at.is_loved());
    let still_three: i64 = at
        .library
        .read(move |db| {
            Ok(db.query_row(
                "SELECT plays_read FROM sync_run WHERE public_uuid = ?1",
                [run.as_bytes()],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(still_three, 3);

    at.library
        .close_sync_run(
            run,
            ritornel_contract::DeviceOutcome::NotStarted,
            None,
            None,
            None,
        )
        .unwrap();
    at.clock.set(T0 + 3 * HOUR);
    let err = at
        .library
        .history()
        .ingest_device_counters(&DeviceCounterRead {
            target: at.target,
            host: at.server,
            entries: &[CounterEntry {
                object_key: key.clone(),
                play_count: 4,
                rating: TEST_HEART_RATING,
            }],
            heart_rating: NonZeroU16::new(TEST_HEART_RATING),
            run: Some(run),
        })
        .unwrap_err();
    assert!(matches!(err, Error::Invalid(_)));
    // Closed-run rejection rolls back the entire transaction: snapshot,
    // observations, and `sync_run.plays_read` remain at 3.
    assert_eq!(
        at.library
            .history()
            .latest_device_counter(at.target, &key)
            .unwrap(),
        Some(LatestCounter {
            play_count: 3,
            rating: TEST_HEART_RATING,
        })
    );
    assert_eq!(
        at.count("SELECT count(*) FROM history_observation WHERE kind = 'device_counter'"),
        3
    );
    let after_rollback: i64 = at
        .library
        .read(move |db| {
            Ok(db.query_row(
                "SELECT plays_read FROM sync_run WHERE public_uuid = ?1",
                [run.as_bytes()],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(after_rollback, 3);
}

#[test]
fn previous_snapshot_scopes_by_device_object_across_epochs() {
    let at = rig();
    let key = ObjectKey::Persistent(0x7777_0001).to_storage();
    let obj1 = at.sync_add_item(1, true, at.first(), 0x7777_0001, [0xa1; 32], None);
    at.clock.set(T0 + HOUR);
    let first = at.ingest(&[CounterEntry {
        object_key: key.clone(),
        play_count: 5,
        rating: TEST_HEART_RATING,
    }]);
    assert_eq!(first.plays, 5);
    assert_eq!(first.loves, 1);

    // End the first device_object and insert a fresh device_object in a new
    // epoch reusing the exact same object_key without seeding a snapshot.
    at.clock.set(T0 + 2 * HOUR);
    at.library
        .write(request(), move |write| {
            let db = write.connection();
            let (epoch1, epoch_num): (i64, i64) = db.query_row(
                "SELECT o.epoch_id, e.number FROM device_object o
                 JOIN device_epoch e ON e.id = o.epoch_id WHERE o.id = ?1",
                [obj1],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            db.execute(
                "UPDATE device_object SET ended_at_ms = ?2, end_reason = 'removed', rev = ?3
                 WHERE id = ?1",
                (obj1, T0 + 2 * HOUR, write.rev()),
            )?;
            db.execute(
                "UPDATE device_epoch SET ended_at_ms = ?2, rev = ?3 WHERE id = ?1",
                (epoch1, T0 + 2 * HOUR, write.rev()),
            )?;
            db.execute(
                "INSERT INTO device_epoch (device_id, number, root_uuid, started_at_ms, rev)
                 VALUES ((SELECT device_id FROM device_object WHERE id = ?1),
                         ?2, randomblob(16), ?3, ?4)",
                (obj1, epoch_num + 1, T0 + 2 * HOUR, write.rev()),
            )?;
            let new_epoch = db.last_insert_rowid();
            db.execute(
                "INSERT INTO device_object
                   (device_id, epoch_id, track_id, source_item_id, source_revision_id,
                    object_key, projection_key, size_bytes, sampled_hash, file_hash,
                    written_at_ms, rev)
                 SELECT device_id, ?2, track_id, source_item_id, source_revision_id,
                        object_key, projection_key, size_bytes, sampled_hash, file_hash,
                        ?3, ?4
                 FROM device_object WHERE id = ?1",
                (obj1, new_epoch, T0 + 2 * HOUR, write.rev()),
            )?;
            Ok(String::new())
        })
        .unwrap();

    // Reading play_count = 3 on the new (device_object_id, epoch_id) must NOT
    // see the old object's play_count = 5 snapshot as a reset: all 3 plays
    // are ingested cleanly and latest_device_counter returns the live object.
    at.clock.set(T0 + 3 * HOUR);
    let second = at.ingest(&[CounterEntry {
        object_key: key.clone(),
        play_count: 3,
        rating: 0,
    }]);
    assert_eq!(second.plays, 3);
    assert_eq!(
        at.library
            .history()
            .latest_device_counter(at.target, &key)
            .unwrap(),
        Some(LatestCounter {
            play_count: 3,
            rating: 0,
        })
    );
    assert_eq!(at.count("SELECT count(*) FROM play_event WHERE counts"), 8);
}

#[test]
fn undated_counter_set_recording_windows_on_rebind() {
    let at = rig();
    let key = ObjectKey::Persistent(0x8888_0001).to_storage();
    at.sync_add_item(1, true, at.first(), 0x8888_0001, [0xb1; 32], None);
    at.clock.set(T0 + HOUR);
    let done = at.ingest(&[CounterEntry {
        object_key: key,
        play_count: 2,
        rating: 0,
    }]);
    assert_eq!(done.plays, 2);

    let (endpoint_pid, first_rec, second_rec, second_track): (Id, i64, Id, Id) = at
        .library
        .read(|db| {
            let ep: [u8; 16] = db.query_row(
                "SELECT e.public_uuid FROM history_endpoint e
                 JOIN device t ON t.endpoint_id = e.id WHERE t.public_uuid = ?1",
                [at.target.as_bytes()],
                |r| r.get(0),
            )?;
            let first_rec: i64 = db.query_row(
                "SELECT recording_id FROM placement WHERE track_id = ?1",
                [at.appearance],
                |r| r.get(0),
            )?;
            let (rec2, ta2): ([u8; 16], [u8; 16]) = db.query_row(
                "SELECT r.public_uuid, ta.public_uuid FROM track ta
                 JOIN recording r ON r.id = ta.recording_id WHERE ta.id = ?1",
                [at.second_appearance],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            Ok((
                Id::from_bytes(ep),
                first_rec,
                Id::from_bytes(rec2),
                Id::from_bytes(ta2),
            ))
        })
        .unwrap();

    // A partially overlapping window (starts after `not_before_ms = written_at_ms = T0`)
    // must NOT affect the counter plays (`[not_before_ms, not_after_ms] = [T0, T0 + HOUR]`).
    at.library
        .history()
        .set_observation_recording(
            request(),
            CorrectionTargets::Window {
                endpoint: endpoint_pid,
                from_ms: Some(T0 + 1),
                to_ms: Some(T0 + HOUR + 1),
                source_item: None,
            },
            Some(second_rec),
            Some(second_track),
            Some("partial".to_owned()),
        )
        .unwrap();
    assert_eq!(
        at.count(&format!(
            "SELECT count(*) FROM play_event WHERE recording_id = {first_rec}"
        )),
        2
    );

    // A bounded window covering `[not_before_ms, not_after_ms]` applies and
    // stays applied across incremental `rebind` and full `rebuild_history`.
    let (_, corr_id) = at
        .library
        .history()
        .set_observation_recording(
            request(),
            CorrectionTargets::Window {
                endpoint: endpoint_pid,
                from_ms: Some(T0),
                to_ms: Some(T0 + HOUR + 1),
                source_item: None,
            },
            Some(second_rec),
            Some(second_track),
            Some("contained".to_owned()),
        )
        .unwrap();
    assert_eq!(
        at.count(&format!(
            "SELECT count(*) FROM play_event WHERE recording_id = {first_rec}"
        )),
        0
    );
    at.library
        .write(request(), move |write| {
            ritornel_history::test_helpers::rebind(write)?;
            Ok(String::new())
        })
        .unwrap();
    assert_eq!(
        at.count(&format!(
            "SELECT count(*) FROM play_event WHERE recording_id = {first_rec}"
        )),
        0
    );
    let diff = at
        .library
        .history()
        .rebuild_history(request(), true, |r| {
            format!("{}:{}:{}", r.before, r.after, r.changed)
        })
        .unwrap();
    assert_eq!(diff, "2:2:0");

    // Revoking the contained-window correction restores the source item's placement.
    at.library
        .history()
        .revoke_correction(request(), corr_id, Some("undo".to_owned()))
        .unwrap();
    assert_eq!(
        at.count(&format!(
            "SELECT count(*) FROM play_event WHERE recording_id = {first_rec}"
        )),
        2
    );
}

#[test]
fn retag_preserves_counter_and_rating_baseline() {
    let at = rig();
    let key = ObjectKey::Persistent(0x8888_0001).to_storage();
    let obj1 = at.sync_add(1, true, 0x8888_0001, [0xaa; 32]);

    at.clock.set(T0 + HOUR);
    let first = at.ingest(&[CounterEntry {
        object_key: key.clone(),
        play_count: 2,
        rating: TEST_HEART_RATING,
    }]);
    assert_eq!((first.plays, first.loves), (2, 1));

    // A metadata-only retag replaces `obj1` with a new `device_object` carrying
    // no `'written'` snapshot of its own. The next read must carry `(2, 8)`
    // across the retag without double-counting plays or loves.
    at.clock.set(T0 + 2 * HOUR);
    let obj2 = at.sync_retag(2, obj1, 0x8888_0001, [0xbb; 32]);
    assert_ne!(obj1, obj2);
    assert_eq!(
        at.library
            .history()
            .latest_device_counter(at.target, &key)
            .unwrap(),
        Some(LatestCounter {
            play_count: 2,
            rating: TEST_HEART_RATING,
        })
    );

    at.clock.set(T0 + 3 * HOUR);
    let same = at.ingest(&[CounterEntry {
        object_key: key.clone(),
        play_count: 2,
        rating: TEST_HEART_RATING,
    }]);
    assert_eq!((same.plays, same.loves), (0, 0));

    at.clock.set(T0 + 4 * HOUR);
    let plus_one = at.ingest(&[CounterEntry {
        object_key: key.clone(),
        play_count: 3,
        rating: TEST_HEART_RATING,
    }]);
    assert_eq!((plus_one.plays, plus_one.loves), (1, 0));

    at.clock.set(T0 + 5 * HOUR);
    let unhearted = at.ingest(&[CounterEntry {
        object_key: key,
        play_count: 3,
        rating: 0,
    }]);
    assert_eq!((unhearted.plays, unhearted.loves), (0, 1));
    assert_eq!(
        at.count("SELECT count(*) FROM listener_rating WHERE kind = 'love' AND cleared = 1"),
        1
    );
}

#[test]
fn migrated_v01_bounded_set_recording_on_counter_play_needs_rebuild_and_rederives() {
    let scratch = Scratch::new();
    let path = crate::testing::imported(scratch.path(), |db| {
        crate::testing::library_at_schema_twelve(db);
        crate::testing::in_place(db, 13);
        db.execute_batch(include_str!(
            "../../../ritornel-migrate/tests/fixtures/library/0013.sql"
        ))
        .unwrap();
        crate::testing::in_place(db, 16);
        db.execute_batch(
            "INSERT INTO library_revision
               (rev, command_id, method, client_session_pid, client_kind, committed_at_ms)
             VALUES
               (9, X'f9f9f9f9f9f9f9f9f9f9f9f9f9f9f9f9', 'history.correct',
                X'5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a', 'person', 1794780007000);
             UPDATE library_meta SET rev = 9 WHERE id = 1;
             INSERT INTO history_observation
               (id, endpoint_id, source_key, kind, source_item_id, listener_id,
                captured_at_utc_ms, received_at_utc_ms, zone_basis, payload_json, rev)
             VALUES
               (921, 90, X'c4c4c4c4', 'correction', NULL, 1,
                1794780007000, 1794780007000, 'none', '{}', 9);
             INSERT INTO observation_correction
               (observation_id, verb, set_listener_id, target_endpoint_id,
                target_from_utc_ms, target_to_utc_ms, clock_offset_ms, note,
                actor_session_pid, rev)
             VALUES
               (921, 'set_recording', NULL, 90, 1794780002000, 1794780006001,
                NULL, 'bounded counter window', X'5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a', 9);
             INSERT INTO correction_recording
               (correction_id, recording_id, appearance_id, source_item_id, rev)
             VALUES (921, 18, NULL, NULL, 9);
             INSERT INTO play_event
               (id, public_id, listener_id, recording_id, appearance_id, source_item_id,
                event_at_utc_ms, time_anchor, clock_basis, zone_basis, calendar_basis,
                not_before_ms, not_after_ms, evidence_class, outcome, counts, count_basis,
                play_rule_version, grouper_version, excluded, rev)
             VALUES
               (1, X'0102030405060708090a0b0c0d0e0f10', 1, 10, 13, 1,
                NULL, 'none', 'none', 'none', 'none',
                1794780002000, 1794780006000, 'observed', 'listened', 1,
                'device_position', 1, 5, 0, 8);
             INSERT INTO play_event_observation (id, play_event_id, observation_id, role, rev)
             VALUES (1, 1, 920, 'primary', 8);",
        )
        .unwrap();
    });
    let library = LibraryStore::open(
        &path,
        Id::from_bytes([0x01; 16]),
        Arc::new(FixedClock::at(1_794_780_010_000)),
        Arc::new(CountingEntropy::default()),
    )
    .unwrap();
    assert!(library.history().history_needs_rebuild().unwrap());
    library
        .history()
        .rebuild_history(request(), false, |r| {
            format!("{}:{}:{}", r.before, r.after, r.changed)
        })
        .unwrap();
    assert!(!library.history().history_needs_rebuild().unwrap());
    let rec_id: i64 = library
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT pe.recording_id FROM play_event pe
                 JOIN play_event_observation peo ON peo.play_event_id = pe.id
                 WHERE peo.observation_id = 920",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    let second_rec: i64 = library
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT id FROM recording WHERE display_title = 'Salt Lantern'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(rec_id, second_rec);
}

#[test]
fn removed_object_does_not_widen_not_before_ms_for_readded_object() {
    let at = rig();
    at.set_read_plays(false);
    let key = ObjectKey::Persistent(0x9999_0001).to_storage();
    let obj1 = at.sync_add(1, true, 0x9999_0001, [0xa1; 32]);

    // Remove the object at T0 + HOUR, then re-add the same object key at
    // T0 + 2 * HOUR with read_plays still off (no snapshot seeded on either).
    at.clock.set(T0 + HOUR);
    at.library
        .write(request(), move |write| {
            write.connection().execute(
                "UPDATE device_object SET ended_at_ms = ?2, end_reason = 'removed', rev = ?3
                 WHERE id = ?1",
                params![obj1, T0 + HOUR, write.rev()],
            )?;
            Ok(String::new())
        })
        .unwrap();
    at.clock.set(T0 + 2 * HOUR);
    at.sync_add(2, false, 0x9999_0001, [0xa2; 32]);

    at.set_read_plays(true);
    at.clock.set(T0 + 3 * HOUR);
    let done = at.ingest(&[CounterEntry {
        object_key: key,
        play_count: 1,
        rating: 0,
    }]);
    assert_eq!(done.plays, 1);

    let (not_before_ms, not_after_ms): (i64, i64) = at
        .library
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT not_before_ms, not_after_ms FROM play_event",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(
        (not_before_ms, not_after_ms),
        (T0 + 2 * HOUR, T0 + 3 * HOUR)
    );
}

#[test]
fn missing_object_does_not_leak_snapshot_or_window_to_readded_object() {
    let at = rig();
    let key = ObjectKey::Persistent(0x9999_0002).to_storage();
    let obj1 = at.sync_add(1, true, 0x9999_0002, [0xa3; 32]);

    at.clock.set(T0 + HOUR);
    let first = at.ingest(&[CounterEntry {
        object_key: key.clone(),
        play_count: 5,
        rating: TEST_HEART_RATING,
    }]);
    assert_eq!((first.plays, first.loves), (5, 1));

    // Close the first object as absent ('missing') at T0 + 2h, then re-add the
    // same object key independently at T0 + 3h without seeding a snapshot.
    at.clock.set(T0 + 2 * HOUR);
    at.library
        .write(request(), move |write| {
            let db = write.connection();
            db.execute(
                "UPDATE device_object SET ended_at_ms = ?2, end_reason = 'missing', rev = ?3
                 WHERE id = ?1",
                params![obj1, T0 + 2 * HOUR, write.rev()],
            )?;
            db.execute(
                "INSERT INTO device_object
                   (device_id, epoch_id, track_id, source_item_id, source_revision_id,
                    object_key, projection_key, size_bytes, sampled_hash, file_hash,
                    written_at_ms, rev)
                 SELECT device_id, epoch_id, track_id, source_item_id, source_revision_id,
                        object_key, projection_key, size_bytes, sampled_hash, file_hash,
                        ?2, ?3
                 FROM device_object WHERE id = ?1",
                params![obj1, T0 + 3 * HOUR, write.rev()],
            )?;
            Ok(String::new())
        })
        .unwrap();

    // Reading (2, 0) on the independent re-added object must NOT see the prior
    // 'missing' object's play_count=5 snapshot as a reset or inherit T0: it
    // emits 2 new plays bounded to [T0 + 3h, T0 + 4h].
    at.clock.set(T0 + 4 * HOUR);
    let second = at.ingest(&[CounterEntry {
        object_key: key,
        play_count: 2,
        rating: 0,
    }]);
    assert_eq!((second.plays, second.loves), (2, 0));
    let bounds: Vec<(i64, i64)> = at
        .library
        .read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT not_before_ms, not_after_ms FROM play_event
                 WHERE not_before_ms >= ?1 ORDER BY id",
            )?;
            let rows = stmt.query_map([T0 + 3 * HOUR], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap();
    assert_eq!(bounds, vec![(T0 + 3 * HOUR, T0 + 4 * HOUR); 2]);
}

#[test]
fn retagged_away_key_readded_independently_starts_fresh_window() {
    let at = rig();
    at.set_read_plays(false);
    let key_k = ObjectKey::Persistent(0x9999_0003).to_storage();
    let obj_k1 = at.sync_add(1, true, 0x9999_0003, [0xb1; 32]);

    // Replace K@T0 with L at T0 + HOUR, then independently add K again at
    // T0 + 2 * HOUR (`replaces_object_id = NULL`). Reading K at T0 + 3 * HOUR
    // must bound K@T2 to [T0 + 2h, T0 + 3h], NOT [T0, T0 + 3h].
    at.clock.set(T0 + HOUR);
    at.sync_replace(
        2,
        obj_k1,
        (at.item, at.revision),
        0x9999_0004,
        [0xb2; 32],
        None,
    );
    at.clock.set(T0 + 2 * HOUR);
    at.sync_add(3, false, 0x9999_0003, [0xb3; 32]);

    at.set_read_plays(true);
    at.clock.set(T0 + 3 * HOUR);
    let done = at.ingest(&[CounterEntry {
        object_key: key_k,
        play_count: 1,
        rating: 0,
    }]);
    assert_eq!(done.plays, 1);

    let (not_before_ms, not_after_ms): (i64, i64) = at
        .library
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT not_before_ms, not_after_ms FROM play_event",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(
        (not_before_ms, not_after_ms),
        (T0 + 2 * HOUR, T0 + 3 * HOUR)
    );
}

#[test]
fn migrated_v01_pruned_retag_preserves_counter_and_rating_baseline() {
    let scratch = Scratch::new();
    let path = crate::testing::imported(scratch.path(), |db| {
        crate::testing::library_at_schema_twelve(db);
        crate::testing::in_place(db, 13);
        db.execute_batch(include_str!(
            "../../../ritornel-migrate/tests/fixtures/library/0013.sql"
        ))
        .unwrap();
        crate::testing::in_place(db, 16);
        db.execute_batch(
            "UPDATE sync_object
             SET ended_at_ms = written_at_ms, end_reason = 'replaced'
             WHERE id = 1;
             INSERT INTO sync_object
               (id, target_id, epoch_id, appearance_id, source_item_id, source_revision_id,
                object_key, projection_key, size_bytes, sampled_hash, file_hash,
                written_at_ms, rev)
             SELECT 2, target_id, epoch_id, appearance_id, source_item_id, source_revision_id,
                    object_key, projection_key, size_bytes, sampled_hash, file_hash,
                    ended_at_ms, rev
             FROM sync_object WHERE id = 1;",
        )
        .unwrap();
    });
    let library = LibraryStore::open(
        &path,
        Id::from_bytes([0x01; 16]),
        Arc::new(FixedClock::at(1_794_780_020_000)),
        Arc::new(CountingEntropy::default()),
    )
    .unwrap();
    let (target_pid, object_key, replaces): (Id, String, Option<i64>) = library
        .read(|conn| {
            let pid = conn.query_row("SELECT public_uuid FROM device WHERE id = 1", [], |r| {
                Ok(Id::from_bytes(r.get(0)?))
            })?;
            let (key, replaces) = conn.query_row(
                "SELECT object_key, replaces_object_id FROM device_object WHERE id = 2",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            Ok((pid, key, replaces))
        })
        .unwrap();
    assert_eq!(replaces, Some(1));

    let done = library
        .history()
        .ingest_device_counters(&DeviceCounterRead {
            target: target_pid,
            host: Id::from_bytes([0x01; 16]),
            heart_rating: NonZeroU16::new(TEST_HEART_RATING),
            entries: &[CounterEntry {
                object_key,
                play_count: 1,
                rating: 0,
            }],
            run: None,
        })
        .unwrap();
    assert_eq!((done.plays, done.loves), (0, 0));
}

#[test]
fn migrated_v01_dual_same_ms_retag_preserves_pruned_counter_delta() {
    let scratch = Scratch::new();
    let path = crate::testing::imported(scratch.path(), |db| {
        crate::testing::library_at_schema_twelve(db);
        crate::testing::in_place(db, 13);
        db.execute_batch(include_str!(
            "../../../ritornel-migrate/tests/fixtures/library/0013.sql"
        ))
        .unwrap();
        crate::testing::in_place(db, 16);
        db.execute_batch(
            "INSERT INTO device_counter_read (id, endpoint_id, read_at_ms, host_server_id, rev)
             VALUES (2, 90, 1794780008000, 1, 8);
             INSERT INTO device_counter_snapshot
               (id, endpoint_id, read_id, sync_object_id, object_key, kind, at_ms,
                play_count, rating, rev)
             VALUES (2, 90, 2, 1, 'Music/Moss Arcade/Tin Weather/01.flac', 'read',
                     1794780008000, 7, 0, 8);
             UPDATE sync_object
             SET ended_at_ms = 1794780010000, end_reason = 'replaced'
             WHERE id = 1;
             INSERT INTO sync_object
               (id, target_id, epoch_id, appearance_id, source_item_id, source_revision_id,
                object_key, projection_key, size_bytes, sampled_hash, file_hash,
                written_at_ms, ended_at_ms, end_reason, rev)
             SELECT 2, target_id, epoch_id, 21, 2, 2,
                    'Glass Harbor/Harbor Fog/01 Salt Lantern.flac', projection_key, size_bytes,
                    sampled_hash, file_hash, written_at_ms, 1794780010000, 'replaced', rev
             FROM sync_object WHERE id = 1;
             INSERT INTO sync_object
               (id, target_id, epoch_id, appearance_id, source_item_id, source_revision_id,
                object_key, projection_key, size_bytes, sampled_hash, file_hash,
                written_at_ms, rev)
             SELECT 3, target_id, epoch_id, appearance_id, source_item_id, source_revision_id,
                    object_key, projection_key, size_bytes, sampled_hash, file_hash,
                    1794780010000, rev
             FROM sync_object WHERE id = 1;
             INSERT INTO sync_object
               (id, target_id, epoch_id, appearance_id, source_item_id, source_revision_id,
                object_key, projection_key, size_bytes, sampled_hash, file_hash,
                written_at_ms, rev)
             SELECT 4, target_id, epoch_id, appearance_id, source_item_id, source_revision_id,
                    object_key, projection_key, size_bytes, sampled_hash, file_hash,
                    1794780010000, rev
             FROM sync_object WHERE id = 2;
             INSERT INTO sync_action
               (id, public_id, run_id, target_id, ordinal, kind, reason, appearance_id,
                source_item_id, source_revision_id, object_id, object_key, projection_key, bytes,
                expect_old_bytes, expect_old_sampled, expect_new_bytes, expect_new_sampled,
                expect_new_hash, state, detail_json, issued_at_ms, ended_at_ms, rev)
             SELECT 2, randomblob(16), run_id, target_id, 1, 'retag', 'metadata', 21, 2, 2, 2,
                    'Glass Harbor/Harbor Fog/01 Salt Lantern.flac', projection_key, bytes, 1000,
                    zeroblob(32), expect_new_bytes, expect_new_sampled, expect_new_hash, 'done',
                    '{}', 1794780010000, 1794780010000, rev
             FROM sync_action WHERE id = 1;",
        )
        .unwrap();
    });
    let library = LibraryStore::open(
        &path,
        Id::from_bytes([0x01; 16]),
        Arc::new(FixedClock::at(1_794_780_020_000)),
        Arc::new(CountingEntropy::default()),
    )
    .unwrap();
    let (target_pid, object_key, lineage): (Id, String, Vec<(i64, Option<i64>)>) = library
        .read(|conn| {
            let pid = conn.query_row("SELECT public_uuid FROM device WHERE id = 1", [], |r| {
                Ok(Id::from_bytes(r.get(0)?))
            })?;
            let key = conn.query_row(
                "SELECT object_key FROM device_object WHERE id = 3",
                [],
                |r| r.get(0),
            )?;
            let lineage = conn
                .prepare("SELECT id, replaces_object_id FROM device_object ORDER BY id")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok((pid, key, lineage))
        })
        .unwrap();
    assert_eq!(
        lineage,
        vec![(1, None), (2, None), (3, Some(1)), (4, Some(2))]
    );

    let done = library
        .history()
        .ingest_device_counters(&DeviceCounterRead {
            target: target_pid,
            host: Id::from_bytes([0x01; 16]),
            heart_rating: NonZeroU16::new(TEST_HEART_RATING),
            entries: &[CounterEntry {
                object_key,
                play_count: 8,
                rating: 0,
            }],
            run: None,
        })
        .unwrap();
    assert_eq!((done.plays, done.loves), (1, 0));
}
