use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroU16;
use std::sync::Arc;

use ritornel_contract::{
    DeviceBasis, DeviceChoice, DeviceDelivery, DeviceFormat, DeviceHow, DeviceKind,
    DeviceLossyTarget, DeviceNotSent, DeviceOutcome, DeviceWhenFull, Format, SyncActionErrorCode,
    SyncActionKind as Kind, SyncActionReason as Reason,
};
use ritornel_device::{
    Digest, Expected, MetadataMode, Object, ObjectKey, ObjectKeyKind, PlaySource, Signature,
    Storage, Token,
};
use ritornel_store::{InvalidationSet, WriteScope};
use rusqlite::params;

use crate::Clock;
use crate::sync::{
    Choice, Closing, DoubtFound, EndReason, FileSize, FrozenAction, FrozenRun, Inputs, Issue, Made,
    Master, MtpIdentity, Names, Naming, NewTarget, OpenRun, Plan, PlanRow, RowDetail, Seen,
    Settings, Settled, Speed, StoredProbe, TargetChanges, TargetIdentity, Track, Unit,
    WindowResult, signature_text,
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
        let track = TrackRef {
            item,
            revision,
            ..self.first()
        };
        self.sync_replace_settled(run_n, old_obj, track, (new_puoid, proj), carry, false)
    }

    /// `sync_replace`, cut off before the old copy was deleted if `old_remains`.
    fn sync_replace_settled(
        &self,
        run_n: u8,
        old_obj: i64,
        track: TrackRef,
        (new_puoid, proj): (u128, [u8; 32]),
        carry: Option<(u32, u16)>,
        old_remains: bool,
    ) -> i64 {
        self.sync_replace_with_reason(
            run_n,
            (old_obj, Reason::Audio),
            track,
            (new_puoid, proj),
            carry,
            old_remains,
        )
    }

    fn sync_replace_with_reason(
        &self,
        run_n: u8,
        (old_obj, reason): (i64, Reason),
        track: TrackRef,
        (new_puoid, proj): (u128, [u8; 32]),
        carry: Option<(u32, u16)>,
        old_remains: bool,
    ) -> i64 {
        let run = self.open_and_freeze(
            run_n,
            vec![self.replace_action(run_n, old_obj, track, reason, proj)],
        );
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
                    settled: Some(Settled::Done { old_remains }),
                    written_key: Some(ObjectKey::Persistent(new_puoid)),
                    failed: None,
                }],
                Vec::new(),
            )
            .unwrap();
        self.library
            .close_sync_run(run, DeviceOutcome::Complete, None, None, None)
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

    fn open_and_freeze(&self, run_n: u8, actions: Vec<FrozenAction>) -> Id {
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
                    library_revision: i64::from(run_n),
                    probe: probe(),
                    actions,
                },
            )
            .unwrap();
        run
    }

    fn replace_action(
        &self,
        run_n: u8,
        old_obj: i64,
        track: TrackRef,
        reason: Reason,
        proj: [u8; 32],
    ) -> FrozenAction {
        FrozenAction {
            row: PlanRow {
                id: id(run_n + 50),
                kind: Kind::Replace,
                reason,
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
            object: Some(old_obj),
            key: Some(ProjectionKey::from_bytes(proj)),
            expect_old: Some(expected(1).signature),
            left_out: None,
        }
    }

    fn add_action(&self, run_n: u8, track: TrackRef, proj: [u8; 32]) -> FrozenAction {
        FrozenAction {
            row: PlanRow {
                id: id(run_n + 50),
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
        }
    }

    fn issue_and_cut_off(&self, run_n: u8, action: FrozenAction, carry: Option<(u32, u16)>) {
        let run = self.open_and_freeze(run_n, vec![action]);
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
            .close_sync_run(run, DeviceOutcome::CutOff, None, None, None)
            .unwrap();
    }

    fn sync_add_failed(
        &self,
        run_n: u8,
        track: TrackRef,
        proj: [u8; 32],
        carry: Option<(u32, u16)>,
    ) {
        let run = self.open_and_freeze(run_n, vec![self.add_action(run_n, track, proj)]);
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
                    settled: None,
                    written_key: None,
                    failed: Some((
                        "failed",
                        SyncActionErrorCode::WriteFailed,
                        Some("device busy".to_owned()),
                    )),
                }],
                Vec::new(),
            )
            .unwrap();
        self.library
            .close_sync_run(run, DeviceOutcome::FailedInPart, None, None, None)
            .unwrap();
    }

    fn close_object(&self, object: i64, reason: EndReason) {
        self.library
            .sync_close(self.target, vec![Closing { object, reason }])
            .unwrap();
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
        let scoped = request().scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
        self.library
            .write(scoped, move |write| {
                let db = write.connection();
                let (src_inst, asset_id): (i64, i64) = db.query_row(
                    "SELECT si.source_id, sr.audio_asset_id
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
                       (public_uuid, source_id, item_kind, provider_key,
                        first_seen_at_ms, rev)
                     VALUES (?1, ?2, 'file', ?3, ?4, ?5)",
                    params![pid.as_bytes(), src_inst, provider_key, T0, write.rev()],
                )?;
                let item_b = db.last_insert_rowid();
                db.execute(
                    "INSERT INTO source_item_revision
                       (source_item_id, revision_number, payload_hash, payload_zstd, audio_asset_id,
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

    fn recording_plays(&self) -> i64 {
        self.count("SELECT count(*) FROM play_event")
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
        at.count("SELECT count(*) FROM device_read WHERE kind = 'device_counter'"),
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
        assert_eq!(play.not_before_at_ms, Some(T0 + HOUR));
        assert_eq!(play.not_after_at_ms, Some(T0 + 2 * HOUR));
        assert_eq!(
            play.delivery,
            DeviceDelivery::NotSent {
                why: DeviceNotSent::Undated
            }
        );
    }
    assert_eq!(key2_plays[0].not_before_at_ms, Some(T0));
    assert_eq!(key2_plays[0].not_after_at_ms, Some(T0 + 2 * HOUR));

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
fn counter_player_reports_at_a_counter_endpoint_with_no_log_clock() {
    let at = rig();
    at.sync_add(1, true, 0x1111_0001, [0xaa; 32]);
    let bound = "FROM device t JOIN history_endpoint e ON e.id = t.endpoint_id";
    assert_eq!(
        at.count(&format!(
            "SELECT count(*) {bound} WHERE e.kind = 'device_counter' AND t.log_clock IS NULL"
        )),
        1
    );
    let refused = at.library.change_sync_target(
        request(),
        at.target,
        TargetChanges {
            log_clock: Some(ritornel_contract::DeviceLogClock::Utc),
            ..TargetChanges::default()
        },
    );
    assert!(matches!(refused, Err(Error::Invalid(_))), "{refused:?}");
    assert_eq!(
        at.count("SELECT count(*) FROM device WHERE log_clock IS NOT NULL"),
        0
    );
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
    let scoped = request().scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
    let second_rec: i64 = at
        .library
        .write(scoped, move |write| {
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
        assert_eq!(play.not_before_at_ms, Some(T0));
        assert_eq!(play.not_after_at_ms, Some(T0 + 2 * HOUR));
    }
}

#[test]
fn delete_first_replace_old_gone_preserves_pending_replace_carry_for_retry_add() {
    let at = rig();
    let obj1 = at.sync_add(1, true, 0x1111_0001, [0xaa; 32]);
    // In normal `read_plays = true` flow, `obj1`'s (5, 8) counters are read
    // before the Replace runs.
    at.clock.set(T0 + HOUR);
    let initial = at.ingest(&[counters(0x1111_0001, 5, TEST_HEART_RATING)]);
    assert_eq!((initial.plays, initial.loves), (5, 1));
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

    // An error code this server does not know may stand for a cut off, so it
    // keeps the carry here and through the next run's cleanup below. A known
    // code that is no cut off has none.
    let carry_with_code = |code: &'static str| {
        let scoped = request().scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
        at.library
            .write(scoped, move |write| {
                write.connection().execute(
                    "UPDATE sync_action SET error_code = ?1 WHERE kind = 'replace'",
                    [code],
                )?;
                Ok(String::new())
            })
            .unwrap();
        at.library
            .pending_replace_carry(at.target, at.appearance_pid)
            .unwrap()
    };
    assert_eq!(carry_with_code("write_failed"), None);
    assert_eq!(carry_with_code("too_hot"), Some((5, TEST_HEART_RATING)));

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

    // The export gives each counter play with its window.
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
    assert!(counter_obs[0]["deviceCounter"]["notBeforeAtMs"].is_i64());
    assert!(counter_obs[0]["deviceCounter"]["notAfterAtMs"].is_i64());
    assert_eq!(
        counter_obs[0],
        serde_json::json!({
            "capturedAtMs": 1_794_783_600_000_i64,
            "deviceCounter": {
                "file": {
                    "objectKey": "00000000000000000000000011110001",
                    "trackId": "track_01a1e1396f007eafb0b1b2b3b4b5b6b7",
                    "writtenAtMs": 1_794_780_000_000_i64,
                },
                "hostServerId": "server_01a1e1396f007021a223242526272829",
                "notAfterAtMs": 1_794_783_600_000_i64,
                "notBeforeAtMs": 1_794_780_000_000_i64,
                "objectKey": "00000000000000000000000011110001",
                "playCount": 3,
                "playOrdinal": 0,
                "rawDeviceRating": 0,
                "readAtMs": 1_794_783_600_000_i64,
            },
            "endpointId": "endpoint_01a1e1396f007e9fa0a1a2a3a4a5a6a7",
            "externalKey": concat!(
                "636f756e746572000000000000000001",
                "3030303030303030303030303030303030303030303030303131313130303031",
                "0000000000"
            ),
            "item": {
                "itemKind": "file",
                "providerKey": "Moss Arcade/Tin Weather/01.flac",
                "sourceId": "source_01a1e1396f00768788898a8b8c8d8e8f",
                "sourceItemId": "sourceitem_01a1e1396f007ccd8ecfd0d1d2d3d4d5",
            },
            "kind": "device_counter",
            "listenerId": "listener_01a1e1396f007e5fa061626364656667",
            "now": {
                "artist": "Moss Arcade",
                "recordingId": "recording_01a1e1396f0074a5a6a7a8a9aaabacad",
                "title": "Paper Kites",
            },
            "receivedAtMs": 1_794_783_600_000_i64,
            "record": {
                "deviceCounterSnapshotId": 2,
                "deviceReadId": 1,
                "notAfterAtMs": 1_794_783_600_000_i64,
                "notBeforeAtMs": 1_794_780_000_000_i64,
                "objectKey": "00000000000000000000000011110001",
                "playCount": 3,
                "playOrdinal": 0,
                "rawDeviceRating": 0,
            },
            "recordVersion": 1,
            "zoneBasis": "none",
        })
    );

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
    let scoped = request().scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
    at.library
        .write(scoped, move |write| {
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
    let scoped = request().scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
    at.library
        .write(scoped, move |write| {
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
    let scoped = request().scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
    let bad_key = at.library.write(scoped, move |write| {
        write.connection().execute(
            "INSERT INTO device_counter_snapshot
               (endpoint_id, read_id, device_object_id, object_key, kind, taken_at_ms,
                play_count, raw_device_rating, rev)
             VALUES (?1, NULL, ?2, 'wrong-key', 'written', ?3, 0, 0, ?4)",
            params![endpoint_id, obj1, T0 + 2 * HOUR, write.rev()],
        )?;
        Ok(String::new())
    });
    assert!(bad_key.is_err());

    // 2. The observation and its device object must name the same source item.
    let wrong_source_item = at.second_item;
    let scoped = request().scoped(WriteScope::NonCatalog, InvalidationSet::STATS);
    let bad_source = at.library.write(scoped, move |write| {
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
                    "deviceReadId": read_id,
                    "deviceCounterSnapshotId": snapshot_id,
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
    let scoped = request().scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
    at.library
        .write(scoped, move |write| {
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
    let scoped = request().scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
    at.library
        .write(scoped, move |write| {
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

fn counters(puoid: u128, play_count: u32, rating: u16) -> CounterEntry {
    CounterEntry {
        object_key: ObjectKey::Persistent(puoid).to_storage(),
        play_count,
        rating,
    }
}

/// The distinct `(title, not_before, not_after, plays)` of every device play.
fn play_windows(at: &Rig) -> Vec<(String, i64, i64, usize)> {
    let (_, plays) = at
        .library
        .history()
        .device_plays(at.target, None, 0, 100)
        .unwrap();
    let mut windows = std::collections::BTreeMap::new();
    for play in plays {
        let window = (
            play.title.unwrap(),
            play.not_before_at_ms.unwrap(),
            play.not_after_at_ms.unwrap(),
        );
        *windows.entry(window).or_insert(0) += 1;
    }
    windows
        .into_iter()
        .map(|((title, from, to), plays)| (title, from, to, plays))
        .collect()
}

#[test]
fn plays_while_reads_are_off_survive_retag_and_replace_alike() {
    const UNTOUCHED: u128 = 0x1111_0003;
    const RETAGGED: u128 = 0x1111_0001;
    const REPLACED: u128 = 0x1111_0002;
    const REPLACEMENT: u128 = 0x2222_0002;
    let at = rig();
    let third = at
        .library
        .read(|db| {
            Ok(db.query_row(
                "SELECT p.track_id, t.public_uuid, p.source_item_id, si.current_revision_id
                 FROM placement p
                 JOIN track t ON t.id = p.track_id
                 JOIN source_item si ON si.id = p.source_item_id
                 ORDER BY p.source_item_id LIMIT 1 OFFSET 2",
                [],
                |row| {
                    Ok(TrackRef {
                        appearance: row.get("track_id")?,
                        appearance_pid: Id::from_bytes(row.get("public_uuid")?),
                        item: row.get("source_item_id")?,
                        revision: row.get("current_revision_id")?,
                    })
                },
            )?)
        })
        .unwrap();
    let retagged = at.sync_add(1, true, RETAGGED, [0xa1; 32]);
    let replaced = at.sync_add_item(2, false, at.second(), REPLACED, [0xa2; 32], None);
    at.sync_add_item(3, false, third, UNTOUCHED, [0xa3; 32], None);

    // Two plays each are recorded, and an idle read an hour later moves each
    // track's lower bound without a new snapshot.
    let before = [UNTOUCHED, RETAGGED, REPLACED].map(|key| counters(key, 2, 0));
    at.clock.set(T0 + HOUR);
    assert_eq!(at.ingest(&before).plays, 6);
    at.clock.set(T0 + 2 * HOUR);
    assert_eq!(at.ingest(&before), DeviceCounterIngested::default());

    // With reads off, each track gets three more plays and a heart.
    at.set_read_plays(false);
    at.clock.set(T0 + 3 * HOUR);
    at.sync_retag(4, retagged, RETAGGED, [0xb1; 32]);
    let carry = Some((5, TEST_HEART_RATING));
    let written = (REPLACEMENT, [0xb2; 32]);
    at.sync_replace_settled(5, replaced, at.second(), written, carry, false);
    // The live counters are still what the device is given to write.
    assert_eq!(
        at.count(&format!(
            "SELECT count(*) FROM sync_action
             WHERE kind = 'replace' AND carry_play_count = 5
               AND carry_raw_device_rating = {TEST_HEART_RATING}"
        )),
        1
    );

    at.set_read_plays(true);
    at.clock.set(T0 + 4 * HOUR);
    let after = [UNTOUCHED, RETAGGED, REPLACEMENT].map(|key| counters(key, 5, TEST_HEART_RATING));
    let done = at.ingest(&after);
    assert_eq!((done.plays, done.loves), (9, 3));
    let mut expected: Vec<_> = ritornel_playback::test_helpers::ALBUM[..3]
        .iter()
        .flat_map(|track| {
            [
                (track.title.to_owned(), T0, T0 + HOUR, 2),
                (track.title.to_owned(), T0 + 2 * HOUR, T0 + 4 * HOUR, 3),
            ]
        })
        .collect();
    expected.sort();
    assert_eq!(play_windows(&at), expected);
    assert_eq!(
        at.count("SELECT count(DISTINCT source_item_id) FROM listener_rating WHERE cleared = 0"),
        3
    );

    at.clock.set(T0 + 5 * HOUR);
    assert_eq!(at.ingest(&after), DeviceCounterIngested::default());
}

#[test]
fn chained_replaces_while_reads_are_off_keep_recorded_baseline() {
    let at = rig();
    let source = (at.item, at.revision);
    let first = at.sync_add(1, true, 0x1111_0001, [0xa1; 32]);
    at.clock.set(T0 + HOUR);
    assert_eq!(at.ingest(&[counters(0x1111_0001, 2, 0)]).plays, 2);

    at.set_read_plays(false);
    at.clock.set(T0 + 2 * HOUR);
    let carry = Some((4, 0));
    let second = at.sync_replace(2, first, source, 0x2222_0001, [0xa2; 32], carry);
    at.clock.set(T0 + 3 * HOUR);
    let carry = Some((5, TEST_HEART_RATING));
    at.sync_replace(3, second, source, 0x3333_0001, [0xa3; 32], carry);

    at.set_read_plays(true);
    at.clock.set(T0 + 4 * HOUR);
    let done = at.ingest(&[counters(0x3333_0001, 5, TEST_HEART_RATING)]);
    assert_eq!((done.plays, done.loves), (3, 1));
    let title = ritornel_playback::test_helpers::ALBUM[0].title.to_owned();
    assert_eq!(
        play_windows(&at),
        [
            (title.clone(), T0, T0 + HOUR, 2),
            (title, T0 + HOUR, T0 + 4 * HOUR, 3),
        ]
    );
}

#[test]
fn replace_while_reads_are_off_keeps_first_write_time_without_snapshot() {
    let at = rig();
    at.set_read_plays(false);
    let first = at.sync_add(1, true, 0x1111_0001, [0xa1; 32]);
    at.sync_add_item(2, false, at.second(), 0x1111_0002, [0xa2; 32], None);

    // A read of only the other track creates the endpoint.
    at.set_read_plays(true);
    at.clock.set(T0 + HOUR);
    at.ingest(&[counters(0x1111_0002, 0, 0)]);
    assert_eq!(at.count("SELECT count(*) FROM device_counter_snapshot"), 1);

    at.set_read_plays(false);
    at.clock.set(T0 + 2 * HOUR);
    let retagged = at.sync_retag(3, first, 0x1111_0001, [0xb1; 32]);
    at.clock.set(T0 + 3 * HOUR);
    let source = (at.item, at.revision);
    let carry = Some((3, TEST_HEART_RATING));
    at.sync_replace(4, retagged, source, 0x2222_0001, [0xc1; 32], carry);

    at.set_read_plays(true);
    at.clock.set(T0 + 4 * HOUR);
    let done = at.ingest(&[counters(0x2222_0001, 3, TEST_HEART_RATING)]);
    assert_eq!((done.plays, done.loves), (3, 1));
    let title = ritornel_playback::test_helpers::ALBUM[0].title.to_owned();
    assert_eq!(play_windows(&at), [(title, T0, T0 + 4 * HOUR, 3)]);
}

#[test]
fn cut_off_replace_while_reads_are_off_records_plays_once() {
    const OLD: u128 = 0x1111_0001;
    const NEW: u128 = 0x2222_0001;
    let at = rig();
    let old = at.sync_add(1, true, OLD, [0xa1; 32]);

    at.set_read_plays(false);
    at.clock.set(T0 + HOUR);
    let carry = Some((3, TEST_HEART_RATING));
    at.sync_replace_settled(2, old, at.first(), (NEW, [0xa2; 32]), carry, true);

    at.set_read_plays(true);
    at.clock.set(T0 + 2 * HOUR);
    let both = [OLD, NEW].map(|key| counters(key, 3, TEST_HEART_RATING));
    let done = at.ingest(&both);
    assert_eq!((done.plays, done.loves), (3, 1));
}

const REPLACEMENT: u128 = 0x2222_0001;

/// A track last read at `recorded`, then replaced by `REPLACEMENT` carrying
/// `carry` while reads were off. Reads are on again, an hour later.
fn replaced_while_reads_are_off(recorded: (u32, u16), carry: (u32, u16)) -> Rig {
    const ORIGINAL: u128 = 0x1111_0001;
    let at = rig();
    let old = at.sync_add(1, true, ORIGINAL, [0xa1; 32]);
    at.clock.set(T0 + HOUR);
    let (plays, rating) = recorded;
    let done = at.ingest(&[counters(ORIGINAL, plays, rating)]);
    assert_eq!(done.plays, u64::from(plays));
    assert_eq!(at.is_loved(), rating == TEST_HEART_RATING);

    at.set_read_plays(false);
    at.clock.set(T0 + 2 * HOUR);
    let source = (at.item, at.revision);
    at.sync_replace(2, old, source, REPLACEMENT, [0xa2; 32], Some(carry));
    at.set_read_plays(true);
    at.clock.set(T0 + 3 * HOUR);
    at
}

#[test]
fn reset_before_replace_while_reads_are_off_keeps_later_plays_and_love() {
    // Below, at and past the seven plays recorded before the reset.
    for plays in [2, 7, 9] {
        let at = replaced_while_reads_are_off((7, TEST_HEART_RATING), (0, 0));
        let done = at.ingest(&[counters(REPLACEMENT, plays, 0)]);
        assert_eq!((done.plays, done.loves), (u64::from(plays), 0));
        assert!(at.is_loved(), "{plays} plays after the reset");
    }
}

#[test]
fn implausible_jump_before_replace_while_reads_are_off_keeps_later_plays() {
    let at = replaced_while_reads_are_off((2, 0), (2_003, 0));
    let done = at.ingest(&[counters(REPLACEMENT, 2_004, 0)]);
    assert_eq!((done.plays, done.implausible_deltas), (1, 0));
}

#[test]
fn unheart_before_replace_while_reads_are_off_clears_love_once() {
    let at = replaced_while_reads_are_off((2, TEST_HEART_RATING), (2, 0));
    let after = [counters(REPLACEMENT, 2, 0)];
    let done = at.ingest(&after);
    assert_eq!((done.plays, done.loves), (0, 1));
    assert!(!at.is_loved());
    at.clock.set(T0 + 4 * HOUR);
    assert_eq!(at.ingest(&after), DeviceCounterIngested::default());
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
    let scoped = request().scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
    at.library
        .write(scoped, move |write| {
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
    let scoped = request().scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
    at.library
        .write(scoped, move |write| {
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
fn write_scope_for_sync_target() {
    let at = rig();
    super::assert_non_catalog_commit(&at.library, crate::InvalidationSet::NONE, || {
        add_zune_target(&at.library, "SECOND-DEVICE");
    });
}

#[test]
fn write_scope_for_sync_object_closure() {
    let at = rig();
    let object = at.sync_add(1, true, 1, [0xaa; 32]);
    super::assert_non_catalog_commit(&at.library, crate::InvalidationSet::NONE, || {
        let closing = crate::sync::Closing {
            object,
            reason: crate::sync::EndReason::Missing,
        };
        at.library.sync_close(at.target, vec![closing]).unwrap();
    });
}

#[test]
fn write_scope_for_counter_changes() {
    use crate::InvalidationSet as Domains;

    let at = rig();
    at.sync_add(1, true, 1, [0xaa; 32]);
    for (play_count, rating, touched) in [
        (0, 0, Domains::NONE),
        (1, 0, Domains::STATS),
        (1, TEST_HEART_RATING, Domains::RATINGS),
        (2, 0, Domains::STATS | Domains::RATINGS),
    ] {
        super::assert_non_catalog_commit(&at.library, touched, || {
            at.ingest(&[CounterEntry {
                object_key: ObjectKey::Persistent(1).to_storage(),
                play_count,
                rating,
            }]);
        });
    }
}

#[test]
fn cut_off_replace_before_first_enable_records_plays_and_love_once() {
    const OLD: u128 = 0x1111_0001;
    const NEW: u128 = 0x2222_0001;
    let at = rig();
    at.set_read_plays(false);
    let old = at.sync_add(1, true, OLD, [0xa1; 32]);

    at.clock.set(T0 + HOUR);
    let carry = Some((3, TEST_HEART_RATING));
    at.sync_replace_settled(2, old, at.first(), (NEW, [0xa2; 32]), carry, true);
    assert_eq!(at.count("SELECT count(*) FROM device_counter_snapshot"), 0);

    at.set_read_plays(true);
    at.clock.set(T0 + 2 * HOUR);
    let both = [OLD, NEW].map(|key| counters(key, 3, TEST_HEART_RATING));
    let done = at.ingest(&both);
    assert_eq!((done.plays, done.loves), (3, 1));

    // A second identical read writes nothing, and a subsequent play on the
    // replacement counts once.
    at.clock.set(T0 + 3 * HOUR);
    assert_eq!(at.ingest(&both), DeviceCounterIngested::default());
    at.clock.set(T0 + 4 * HOUR);
    let plus_one = at.ingest(&[counters(NEW, 4, TEST_HEART_RATING)]);
    assert_eq!((plus_one.plays, plus_one.loves), (1, 0));
}

#[test]
fn cut_off_replace_whose_old_copy_is_removed_while_reads_are_off_keeps_plays_and_love() {
    const OLD: u128 = 0x1111_0001;
    const NEW: u128 = 0x2222_0001;
    let at = rig();
    let old = at.sync_add(1, true, OLD, [0xa1; 32]);
    at.clock.set(T0 + HOUR);
    assert_eq!(at.ingest(&[counters(OLD, 2, 0)]).plays, 2);

    at.set_read_plays(false);
    at.clock.set(T0 + 2 * HOUR);
    let carry = Some((5, TEST_HEART_RATING));
    at.sync_replace_settled(2, old, at.first(), (NEW, [0xa2; 32]), carry, true);

    // Later cleanup removes the leftover old copy while reads are still off.
    at.clock.set(T0 + 3 * HOUR);
    at.library
        .sync_close(
            at.target,
            vec![crate::sync::Closing {
                object: old,
                reason: crate::sync::EndReason::Removed,
            }],
        )
        .unwrap();

    at.set_read_plays(true);
    at.clock.set(T0 + 4 * HOUR);
    let done = at.ingest(&[counters(NEW, 5, TEST_HEART_RATING)]);
    assert_eq!((done.plays, done.loves), (3, 1));
    assert!(at.is_loved());
    let title = ritornel_playback::test_helpers::ALBUM[0].title.to_owned();
    assert_eq!(
        play_windows(&at),
        [
            (title.clone(), T0, T0 + HOUR, 2),
            (title, T0 + HOUR, T0 + 4 * HOUR, 3),
        ]
    );
}

#[test]
fn delete_first_replace_retry_add_keeps_unrecorded_plays_and_love() {
    const OLD: u128 = 0x1111_0001;
    const NEW: u128 = 0x2222_0001;
    for re_enable_before_retry in [false, true] {
        let at = rig();
        let old = at.sync_add(1, true, OLD, [0xa1; 32]);
        at.clock.set(T0 + HOUR);
        assert_eq!(at.ingest(&[counters(OLD, 2, 0)]).plays, 2);

        // Issue a Replace carrying (5, 8) while reads are off, cut off as OldGone.
        at.set_read_plays(false);
        at.clock.set(T0 + 2 * HOUR);
        let replace = at.replace_action(2, old, at.first(), Reason::Audio, [0xa2; 32]);
        at.issue_and_cut_off(2, replace, Some((5, TEST_HEART_RATING)));
        let doubts = at
            .library
            .sync_in_doubt(at.target, ObjectKeyKind::Persistent)
            .unwrap();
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

        // A first retry Add fails after being issued, and its run closes.
        at.clock.set(T0 + 3 * HOUR);
        at.sync_add_failed(3, at.first(), [0xa2; 32], Some((5, TEST_HEART_RATING)));

        if re_enable_before_retry {
            at.set_read_plays(true);
        }
        at.clock.set(T0 + 4 * HOUR);
        let carry = at
            .library
            .pending_replace_carry(at.target, at.appearance_pid)
            .unwrap();
        assert_eq!(carry, Some((5, TEST_HEART_RATING)));
        at.sync_add_item(4, false, at.first(), NEW, [0xa2; 32], carry);

        at.set_read_plays(true);
        at.clock.set(T0 + 5 * HOUR);
        let done = at.ingest(&[counters(NEW, 5, TEST_HEART_RATING)]);
        assert_eq!(
            (done.plays, done.loves),
            (3, 1),
            "re_enable_before_retry={re_enable_before_retry}"
        );
        assert!(at.is_loved());
        let title = ritornel_playback::test_helpers::ALBUM[0].title.to_owned();
        assert_eq!(
            play_windows(&at),
            [
                (title.clone(), T0, T0 + HOUR, 2),
                (title, T0 + HOUR, T0 + 5 * HOUR, 3),
            ]
        );
    }
}

#[test]
fn unheart_across_interrupted_master_switch_clears_predecessor_love() {
    const OLD: u128 = 0x2222_0001;
    const NEW: u128 = 0x1111_0001;
    // Sub-case A: unhearted while reads are off, master switch leaves old copy
    // live, then old copy is removed before reads resume.
    {
        let at = rig();
        let (item_b, rev_b) = at.add_replacement_master("replacement-a.flac");
        let old = at.sync_add(1, true, OLD, [0xa1; 32]);
        at.clock.set(T0 + HOUR);
        at.ingest(&[counters(OLD, 2, TEST_HEART_RATING)]);
        assert!(at.is_loved());

        at.set_read_plays(false);
        at.clock.set(T0 + 2 * HOUR);
        let track_b = TrackRef {
            item: item_b,
            revision: rev_b,
            ..at.first()
        };
        at.sync_replace_settled(2, old, track_b, (NEW, [0xa2; 32]), Some((2, 0)), true);
        at.clock.set(T0 + 3 * HOUR);
        at.library
            .sync_close(
                at.target,
                vec![crate::sync::Closing {
                    object: old,
                    reason: crate::sync::EndReason::Removed,
                }],
            )
            .unwrap();

        at.set_read_plays(true);
        at.clock.set(T0 + 4 * HOUR);
        let done = at.ingest(&[counters(NEW, 2, 0)]);
        assert_eq!((done.plays, done.loves), (0, 1));
        assert!(!at.is_loved());
    }

    // Sub-case B: hearted across master switch with old_remains, old removed,
    // then replacement is unhearted.
    {
        let at = rig();
        let (item_b, rev_b) = at.add_replacement_master("replacement-b.flac");
        let old = at.sync_add(1, true, OLD, [0xa1; 32]);
        at.clock.set(T0 + HOUR);
        at.ingest(&[counters(OLD, 2, TEST_HEART_RATING)]);
        assert!(at.is_loved());

        at.set_read_plays(false);
        at.clock.set(T0 + 2 * HOUR);
        let track_b = TrackRef {
            item: item_b,
            revision: rev_b,
            ..at.first()
        };
        at.sync_replace_settled(
            2,
            old,
            track_b,
            (NEW, [0xa2; 32]),
            Some((2, TEST_HEART_RATING)),
            true,
        );
        at.clock.set(T0 + 3 * HOUR);
        at.library
            .sync_close(
                at.target,
                vec![crate::sync::Closing {
                    object: old,
                    reason: crate::sync::EndReason::Removed,
                }],
            )
            .unwrap();

        at.set_read_plays(true);
        at.clock.set(T0 + 4 * HOUR);
        let done = at.ingest(&[counters(NEW, 2, 0)]);
        assert_eq!((done.plays, done.loves), (0, 1));
        assert!(!at.is_loved());
    }

    // Sub-case C: both copies remain live and both are unhearted when reads
    // resume (with NEW sorting before OLD by key).
    {
        let at = rig();
        let (item_b, rev_b) = at.add_replacement_master("replacement-c.flac");
        let old = at.sync_add(1, true, OLD, [0xa1; 32]);
        at.clock.set(T0 + HOUR);
        at.ingest(&[counters(OLD, 2, TEST_HEART_RATING)]);
        assert!(at.is_loved());

        at.set_read_plays(false);
        at.clock.set(T0 + 2 * HOUR);
        let track_b = TrackRef {
            item: item_b,
            revision: rev_b,
            ..at.first()
        };
        at.sync_replace_settled(
            2,
            old,
            track_b,
            (NEW, [0xa2; 32]),
            Some((2, TEST_HEART_RATING)),
            true,
        );

        at.set_read_plays(true);
        at.clock.set(T0 + 3 * HOUR);
        let done = at.ingest(&[counters(NEW, 2, 0), counters(OLD, 2, 0)]);
        assert_eq!((done.plays, done.loves), (0, 1));
        assert!(!at.is_loved());
    }
}

#[test]
fn in_doubt_replace_settled_after_reads_resume_keeps_unrecorded_plays_and_love() {
    const OLD: u128 = 0x1111_0001;
    const NEW: u128 = 0x2222_0001;
    let at = rig();
    let old = at.sync_add(1, true, OLD, [0xa1; 32]);
    at.clock.set(T0 + HOUR);
    assert_eq!(at.ingest(&[counters(OLD, 2, 0)]).plays, 2);

    // Issue a Replace while reads are off, then cut off before settling.
    at.set_read_plays(false);
    at.clock.set(T0 + 2 * HOUR);
    let replace = at.replace_action(2, old, at.first(), Reason::Audio, [0xa2; 32]);
    at.issue_and_cut_off(2, replace, Some((5, TEST_HEART_RATING)));

    // User re-enables read_plays BEFORE reconnecting, so read_session settles
    // the in-doubt Replace while read_plays is already true.
    at.set_read_plays(true);
    at.clock.set(T0 + 3 * HOUR);
    let doubts = at
        .library
        .sync_in_doubt(at.target, ObjectKeyKind::Persistent)
        .unwrap();
    at.library
        .sync_settle(
            at.target,
            ObjectKeyKind::Persistent,
            TEST_COUNTERS,
            vec![DoubtFound {
                row: doubts[0].row,
                new: Some((ObjectKey::Persistent(NEW), expected(2))),
                metadata_unverified: false,
                old: None,
            }],
        )
        .unwrap();

    let done = at.ingest(&[counters(NEW, 5, TEST_HEART_RATING)]);
    assert_eq!((done.plays, done.loves), (3, 1));
    assert!(at.is_loved());
    let title = ritornel_playback::test_helpers::ALBUM[0].title.to_owned();
    assert_eq!(
        play_windows(&at),
        [
            (title.clone(), T0, T0 + HOUR, 2),
            (title, T0 + HOUR, T0 + 3 * HOUR, 3),
        ]
    );
}

#[test]
fn partial_read_recovers_inherited_plays_and_love_when_old_copy_closes() {
    const OLD: u128 = 0x1111_0001;
    const NEW: u128 = 0x2222_0001;
    // Variant 1: existing endpoint, B advances to (6, 8) before A is closed.
    {
        let at = rig();
        let old = at.sync_add(1, true, OLD, [0xa1; 32]);
        at.clock.set(T0 + HOUR);
        assert_eq!(at.ingest(&[counters(OLD, 2, 0)]).plays, 2);

        at.set_read_plays(false);
        at.clock.set(T0 + 2 * HOUR);
        at.sync_replace_settled(
            2,
            old,
            at.first(),
            (NEW, [0xa2; 32]),
            Some((5, TEST_HEART_RATING)),
            true,
        );

        // Partial read observes only B at (6, 8) while A is still open in DB.
        at.set_read_plays(true);
        at.clock.set(T0 + 3 * HOUR);
        let partial = at.ingest(&[counters(NEW, 6, TEST_HEART_RATING)]);
        assert_eq!((partial.plays, partial.loves), (1, 0));
        assert!(!at.is_loved());

        // Later sync closes absent A as missing; next read recovers A's 3
        // unrecorded plays and heart without double-counting B's play.
        at.clock.set(T0 + 4 * HOUR);
        at.close_object(old, EndReason::Missing);
        let recovered = at.ingest(&[counters(NEW, 6, TEST_HEART_RATING)]);
        assert_eq!((recovered.plays, recovered.loves), (3, 1));
        assert!(at.is_loved());
        assert_eq!(at.recording_plays(), 6);

        // Subsequent idle read does not double-count.
        at.clock.set(T0 + 5 * HOUR);
        let again = at.ingest(&[counters(NEW, 6, TEST_HEART_RATING)]);
        assert_eq!((again.plays, again.loves), (0, 0));

        // Exported observations for the recovery read match the replacement's
        // object key and snapshot counters consistently.
        let out = Scratch::new();
        let exported = at
            .library
            .history()
            .export_record(out.path(), T0 + 5 * HOUR)
            .unwrap();
        assert_eq!(exported.plays, 6);
        let new_key = ObjectKey::Persistent(NEW).to_storage();
        let obs_text = std::fs::read_to_string(out.path().join("observations.jsonl")).unwrap();
        let recovered_obs: Vec<serde_json::Value> = obs_text
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|v| v["capturedAtMs"] == T0 + 4 * HOUR)
            .collect();
        assert_eq!(recovered_obs.len(), 3);
        for obs in recovered_obs {
            assert_eq!(obs["deviceCounter"]["objectKey"], new_key);
            assert_eq!(obs["deviceCounter"]["file"]["objectKey"], new_key);
            assert_eq!(obs["deviceCounter"]["playCount"], 6);
            assert_eq!(obs["deviceCounter"]["rawDeviceRating"], TEST_HEART_RATING);
        }
    }

    // Variant 2: first-ever enable (no endpoint before resume), B advances to
    // (6, 8) in a partial read before A is closed as missing.
    {
        let at = rig();
        at.set_read_plays(false);
        let old = at.sync_add(1, true, OLD, [0xa1; 32]);
        at.clock.set(T0 + HOUR);
        at.sync_replace_settled(
            2,
            old,
            at.first(),
            (NEW, [0xa2; 32]),
            Some((5, TEST_HEART_RATING)),
            true,
        );

        at.set_read_plays(true);
        at.clock.set(T0 + 2 * HOUR);
        let partial = at.ingest(&[counters(NEW, 6, TEST_HEART_RATING)]);
        assert_eq!((partial.plays, partial.loves), (1, 0));

        at.clock.set(T0 + 3 * HOUR);
        at.close_object(old, EndReason::Missing);
        let recovered = at.ingest(&[counters(NEW, 6, TEST_HEART_RATING)]);
        assert_eq!((recovered.plays, recovered.loves), (5, 1));
        assert!(at.is_loved());
        assert_eq!(at.recording_plays(), 6);

        at.clock.set(T0 + 4 * HOUR);
        let again = at.ingest(&[counters(NEW, 6, TEST_HEART_RATING)]);
        assert_eq!((again.plays, again.loves), (0, 0));
    }

    // Variant 3: if A was merely absent from the partial read and IS read
    // before being removed, removing A later must NOT double-count A's plays.
    {
        let at = rig();
        at.set_read_plays(false);
        let old = at.sync_add(1, true, OLD, [0xa1; 32]);
        at.clock.set(T0 + HOUR);
        at.sync_replace_settled(
            2,
            old,
            at.first(),
            (NEW, [0xa2; 32]),
            Some((5, TEST_HEART_RATING)),
            true,
        );

        at.set_read_plays(true);
        at.clock.set(T0 + 2 * HOUR);
        assert_eq!(at.ingest(&[counters(NEW, 6, TEST_HEART_RATING)]).plays, 1);

        at.clock.set(T0 + 3 * HOUR);
        let read_old = at.ingest(&[
            counters(OLD, 5, TEST_HEART_RATING),
            counters(NEW, 6, TEST_HEART_RATING),
        ]);
        assert_eq!((read_old.plays, read_old.loves), (5, 1));

        at.clock.set(T0 + 4 * HOUR);
        at.close_object(old, EndReason::Removed);
        let after_remove = at.ingest(&[counters(NEW, 6, TEST_HEART_RATING)]);
        assert_eq!((after_remove.plays, after_remove.loves), (0, 0));
        assert_eq!(at.recording_plays(), 6);
    }
}

#[test]
fn changed_on_device_replace_via_plan_does_not_import_unverified_counters() {
    const OLD: u128 = 0x1111_0001;
    const NEW: u128 = 0x2222_0001;
    let changed_sig = Signature {
        bytes: 99_999,
        sampled: Digest([0xee; 32]),
    };

    // Drive Plan::of with KeepLibrary on a changed-on-device file to confirm
    // the real planner emits Replace + Reason::ChangedOnDevice with no
    // conflict payload (so sync_action.choice is NULL).
    let plan_changed_replace = |at: &Rig| -> FrozenAction {
        let (baselines, _) = at
            .library
            .sync_recorded(at.target, ObjectKeyKind::Persistent)
            .unwrap();
        let baseline = baselines
            .iter()
            .find(|b| b.object_key == ObjectKey::Persistent(OLD))
            .unwrap();
        let units = vec![Unit {
            rule: id(0x90),
            tracks: vec![at.appearance],
        }];
        let mp3 = Format {
            codec: "mp3".to_owned(),
            lossless: false,
            bit_depth: None,
            sample_rate_hz: 44_100,
            bitrate_kbps: Some(245),
        };
        let tracks = HashMap::from([(
            at.appearance,
            Track {
                appearance: at.appearance,
                id: at.appearance_pid,
                album: Some(Id::from_bytes([0x04; 16])),
                names: Names {
                    album_artist: Some("Moss Arcade".to_owned()),
                    album: Some("Tin Weather".to_owned()),
                    title: Some("Paper Kites".to_owned()),
                    disc: None,
                    track: Some(1),
                },
                file: Ok(Made {
                    key: ProjectionKey::from_bytes([0xa2; 32]),
                    codec: Codec::Mp3,
                    how: DeviceHow::AsIs,
                    size: FileSize {
                        bytes: expected(2).signature.bytes,
                        exact: true,
                    },
                    encode_ms: 0,
                    item: at.item,
                    revision: at.revision,
                    from: mp3.clone(),
                    to: mp3,
                }),
            },
        )]);
        let seen = Seen {
            objects: vec![Object {
                key: ObjectKey::Persistent(OLD),
                path: "Artist/Album/01.mp3".to_owned(),
                bytes: changed_sig.bytes,
                modified_ms: Some(10),
            }],
            asked: BTreeMap::new(),
            signed: BTreeMap::from([(ObjectKey::Persistent(OLD), Some(changed_sig))]),
        };
        let mut inputs = Inputs {
            target: at.target,
            key_kind: ObjectKeyKind::Persistent,
            metadata_mode: MetadataMode::OutOfBand,
            naming: Naming {
                music_root: "",
                prefix_bytes: 0,
                max_bytes: 250,
            },
            units: &units,
            tracks: &tracks,
            baselines: &baselines,
            seen: &seen,
            basis: DeviceBasis::Live,
            storage: Storage {
                total_bytes: 1_000_000,
                free_bytes: 500_000,
                cluster_bytes: 1,
            },
            settings: Settings {
                reserve_bytes: Some(0),
                limit_bytes: None,
                when_full: DeviceWhenFull::Ask,
            },
            choices: &[],
            speed: Speed {
                write_bps: 5_000_000,
                encode_rate: 100.0,
            },
            master: &|_| Master::Here,
        };
        let conflict_plan = Plan::of(&inputs);
        assert_eq!(conflict_plan.actions.len(), 1);
        assert_eq!(conflict_plan.actions[0].kind, Kind::Conflict);
        let choices = vec![Choice {
            action: conflict_plan.actions[0].id,
            signature: signature_text(&changed_sig),
            choice: DeviceChoice::KeepLibrary,
        }];
        inputs.choices = &choices;
        let resolved = Plan::of(&inputs);
        assert_eq!(resolved.actions.len(), 1);
        let action = &resolved.actions[0];
        assert_eq!(action.kind, Kind::Replace);
        assert_eq!(action.reason, Reason::ChangedOnDevice);
        assert!(action.conflict.is_none());
        FrozenAction {
            row: PlanRow {
                id: action.id,
                kind: action.kind,
                reason: action.reason.clone(),
                rule: action.rule,
                appearance: action.appearance_id,
                album: action.album,
                path: None,
                bytes: action.size.bytes,
                exact: action.size.exact,
                state: None,
                error: None,
                ended: false,
                ordinal: 0,
                detail: RowDetail::default(),
            },
            appearance: action.appearance,
            source: Some((at.item, at.revision)),
            object: Some(baseline.object),
            key: Some(ProjectionKey::from_bytes([0xa2; 32])),
            expect_old: action.expect_old,
            left_out: None,
        }
    };

    // Subcase 1: completed changed_on_device replace (even with reads enabled).
    {
        let at = rig();
        let _old = at.sync_add(1, true, OLD, [0xa1; 32]);
        at.clock.set(T0 + HOUR);
        assert_eq!(at.ingest(&[counters(OLD, 2, 0)]).plays, 2);

        at.clock.set(T0 + 2 * HOUR);
        let frozen = plan_changed_replace(&at);
        let run = at.open_and_freeze(2, vec![frozen]);
        at.library
            .sync_window(
                run,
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
            .sync_window(
                run,
                ObjectKeyKind::Persistent,
                TEST_COUNTERS,
                vec![WindowResult {
                    ordinal: 0,
                    settled: Some(Settled::Done { old_remains: false }),
                    written_key: Some(ObjectKey::Persistent(NEW)),
                    failed: None,
                }],
                Vec::new(),
            )
            .unwrap();
        at.library
            .close_sync_run(run, DeviceOutcome::Complete, None, None, None)
            .unwrap();

        at.clock.set(T0 + 3 * HOUR);
        let idle = at.ingest(&[counters(NEW, 5, TEST_HEART_RATING)]);
        assert_eq!((idle.plays, idle.loves), (0, 0));
        assert!(!at.is_loved());
        assert_eq!(at.recording_plays(), 2);

        at.clock.set(T0 + 4 * HOUR);
        let plus_one = at.ingest(&[counters(NEW, 6, TEST_HEART_RATING)]);
        assert_eq!((plus_one.plays, plus_one.loves), (1, 0));
    }

    // Subcase 2: old_remains changed_on_device replace followed by old removal.
    {
        let at = rig();
        let old = at.sync_add(1, true, OLD, [0xa1; 32]);
        at.clock.set(T0 + HOUR);
        assert_eq!(at.ingest(&[counters(OLD, 2, 0)]).plays, 2);

        at.clock.set(T0 + 2 * HOUR);
        at.sync_replace_with_reason(
            2,
            (old, Reason::ChangedOnDevice),
            at.first(),
            (NEW, [0xa2; 32]),
            Some((5, TEST_HEART_RATING)),
            true,
        );
        at.clock.set(T0 + 3 * HOUR);
        at.close_object(old, EndReason::Removed);

        at.clock.set(T0 + 4 * HOUR);
        let idle = at.ingest(&[counters(NEW, 5, TEST_HEART_RATING)]);
        assert_eq!((idle.plays, idle.loves), (0, 0));
        assert!(!at.is_loved());
    }

    // Subcase 3: OldGone changed_on_device replace settled via retry Add.
    {
        let at = rig();
        let _old = at.sync_add(1, true, OLD, [0xa1; 32]);
        at.clock.set(T0 + HOUR);
        assert_eq!(at.ingest(&[counters(OLD, 2, 0)]).plays, 2);

        at.clock.set(T0 + 2 * HOUR);
        let frozen = plan_changed_replace(&at);
        at.issue_and_cut_off(2, frozen, Some((5, TEST_HEART_RATING)));
        let doubts = at
            .library
            .sync_in_doubt(at.target, ObjectKeyKind::Persistent)
            .unwrap();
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

        at.clock.set(T0 + 3 * HOUR);
        let carry = at
            .library
            .pending_replace_carry(at.target, at.appearance_pid)
            .unwrap();
        assert_eq!(carry, Some((5, TEST_HEART_RATING)));
        at.sync_add_item(3, false, at.first(), NEW, [0xa2; 32], carry);

        at.clock.set(T0 + 4 * HOUR);
        let idle = at.ingest(&[counters(NEW, 5, TEST_HEART_RATING)]);
        assert_eq!((idle.plays, idle.loves), (0, 0));
        assert!(!at.is_loved());
    }
}

#[test]
fn settled_retry_add_retires_old_gone_carry_across_unrelated_run_cleanup() {
    const OLD: u128 = 0x1111_0001;
    const RECOVERED: u128 = 0x2222_0001;
    const OTHER: u128 = 0x3333_0001;
    const INDEPENDENT: u128 = 0x4444_0001;
    let at = rig();
    let old = at.sync_add(1, true, OLD, [0xa1; 32]);
    at.clock.set(T0 + HOUR);
    assert_eq!(at.ingest(&[counters(OLD, 2, 0)]).plays, 2);

    // Run 2 leaves a failed OldGone Replace carrying (5, 8).
    at.set_read_plays(false);
    at.clock.set(T0 + 2 * HOUR);
    let replace = at.replace_action(2, old, at.first(), Reason::Audio, [0xa2; 32]);
    at.issue_and_cut_off(2, replace, Some((5, TEST_HEART_RATING)));
    let doubts = at
        .library
        .sync_in_doubt(at.target, ObjectKeyKind::Persistent)
        .unwrap();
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

    // Run 3 issues the retry Add carrying (5, 8), then crashes before closing.
    at.clock.set(T0 + 3 * HOUR);
    let retry_add = at.add_action(3, at.first(), [0xa2; 32]);
    at.issue_and_cut_off(3, retry_add, Some((5, TEST_HEART_RATING)));

    // Reconnection settles Run 3's retry Add as done and reads the 3 plays.
    at.clock.set(T0 + 4 * HOUR);
    let doubts = at
        .library
        .sync_in_doubt(at.target, ObjectKeyKind::Persistent)
        .unwrap();
    at.library
        .sync_settle(
            at.target,
            ObjectKeyKind::Persistent,
            TEST_COUNTERS,
            vec![DoubtFound {
                row: doubts[0].row,
                new: Some((ObjectKey::Persistent(RECOVERED), expected(3))),
                metadata_unverified: false,
                old: None,
            }],
        )
        .unwrap();
    at.set_read_plays(true);
    let done = at.ingest(&[counters(RECOVERED, 5, TEST_HEART_RATING)]);
    assert_eq!((done.plays, done.loves), (3, 1));
    assert_eq!(at.recording_plays(), 5);

    // Run 4 completes unrelated work on a second track; its cleanup must retire
    // Run 2's consumed OldGone Replace rather than resurrecting it when Run 3's
    // done Add row is pruned.
    at.clock.set(T0 + 5 * HOUR);
    at.sync_add_item(4, false, at.second(), OTHER, [0xb1; 32], None);
    assert_eq!(
        at.library
            .pending_replace_carry(at.target, at.appearance_pid)
            .unwrap(),
        None
    );

    // If the recovered copy later goes missing and is re-added independently,
    // the stale (5, 8) carry must NOT be resurrected or double-counted.
    let recovered_obj = at
        .library
        .sync_recorded(at.target, ObjectKeyKind::Persistent)
        .unwrap()
        .0
        .into_iter()
        .find(|b| b.object_key == ObjectKey::Persistent(RECOVERED))
        .unwrap()
        .object;
    at.close_object(recovered_obj, EndReason::Missing);
    at.clock.set(T0 + 6 * HOUR);
    at.sync_add_item(5, false, at.first(), INDEPENDENT, [0xa3; 32], None);
    let fresh = at.ingest(&[counters(INDEPENDENT, 0, 0)]);
    assert_eq!((fresh.plays, fresh.loves), (0, 0));
    assert_eq!(at.recording_plays(), 5);
}

#[test]
fn divergent_hearts_on_coexisting_copies_are_order_independent() {
    for (old_key, new_key) in [(0x1111_0001, 0x2222_0001), (0x2222_0001, 0x1111_0001)] {
        // Same-master coexisting copies: A still hearted, B unhearted.
        // Regardless of key order, the still-hearted copy keeps the love.
        let at = rig();
        let old = at.sync_add(1, true, old_key, [0xa1; 32]);
        at.clock.set(T0 + HOUR);
        assert_eq!(at.ingest(&[counters(old_key, 2, 0)]).plays, 2);

        at.set_read_plays(false);
        at.clock.set(T0 + 2 * HOUR);
        at.sync_replace_settled(
            2,
            old,
            at.first(),
            (new_key, [0xa2; 32]),
            Some((5, TEST_HEART_RATING)),
            true,
        );

        at.set_read_plays(true);
        at.clock.set(T0 + 3 * HOUR);
        let done = at.ingest(&[
            counters(old_key, 5, TEST_HEART_RATING),
            counters(new_key, 5, 0),
        ]);
        assert_eq!(done.plays, 3, "old={old_key:#x} new={new_key:#x}");
        assert!(at.is_loved(), "old={old_key:#x} new={new_key:#x}");

        // Removing the leftover hearted copy afterward leaves the love intact.
        at.clock.set(T0 + 4 * HOUR);
        at.close_object(old, EndReason::Removed);
        let after_remove = at.ingest(&[counters(new_key, 5, 0)]);
        assert_eq!((after_remove.plays, after_remove.loves), (0, 0));
        assert!(at.is_loved(), "old={old_key:#x} new={new_key:#x}");

        // When BOTH coexisting copies are unhearted, the love clears once in
        // both key orders.
        let at = rig();
        let old = at.sync_add(1, true, old_key, [0xa1; 32]);
        at.clock.set(T0 + HOUR);
        at.ingest(&[counters(old_key, 2, TEST_HEART_RATING)]);
        assert!(at.is_loved());

        at.set_read_plays(false);
        at.clock.set(T0 + 2 * HOUR);
        at.sync_replace_settled(
            2,
            old,
            at.first(),
            (new_key, [0xa2; 32]),
            Some((2, TEST_HEART_RATING)),
            true,
        );
        at.set_read_plays(true);
        at.clock.set(T0 + 3 * HOUR);
        let done = at.ingest(&[counters(old_key, 2, 0), counters(new_key, 2, 0)]);
        assert_eq!((done.plays, done.loves), (0, 1));
        assert!(!at.is_loved(), "old={old_key:#x} new={new_key:#x}");

        // Inverse divergent-heart direction: A unhearted, B stays hearted.
        // Regardless of key order, the carried heart on B must be recorded.
        let at = rig();
        let old = at.sync_add(1, true, old_key, [0xa1; 32]);
        at.clock.set(T0 + HOUR);
        assert_eq!(at.ingest(&[counters(old_key, 2, 0)]).plays, 2);

        at.set_read_plays(false);
        at.clock.set(T0 + 2 * HOUR);
        at.sync_replace_settled(
            2,
            old,
            at.first(),
            (new_key, [0xa2; 32]),
            Some((5, TEST_HEART_RATING)),
            true,
        );

        at.set_read_plays(true);
        at.clock.set(T0 + 3 * HOUR);
        let done = at.ingest(&[
            counters(old_key, 5, 0),
            counters(new_key, 5, TEST_HEART_RATING),
        ]);
        assert_eq!(
            (done.plays, done.loves),
            (3, 1),
            "old={old_key:#x} new={new_key:#x}"
        );
        assert!(at.is_loved(), "old={old_key:#x} new={new_key:#x}");

        // Subsequent idle read stays silent and keeps the love; unhearting B
        // afterward clears the love cleanly.
        at.clock.set(T0 + 4 * HOUR);
        let idle = at.ingest(&[
            counters(old_key, 5, 0),
            counters(new_key, 5, TEST_HEART_RATING),
        ]);
        assert_eq!((idle.plays, idle.loves), (0, 0));
        at.clock.set(T0 + 5 * HOUR);
        let cleared = at.ingest(&[counters(old_key, 5, 0), counters(new_key, 5, 0)]);
        assert_eq!((cleared.plays, cleared.loves), (0, 1));
        assert!(!at.is_loved(), "old={old_key:#x} new={new_key:#x}");
    }
}

#[test]
fn conflict_override_before_first_enable_does_not_import_unverified_counters() {
    const OLD: u128 = 0x1111_0001;
    const NEW: u128 = 0x2222_0001;
    const OTHER: u128 = 0x3333_0001;

    // Variant 1: completed changed_on_device replace before any endpoint exists.
    {
        let at = rig();
        at.set_read_plays(false);
        let old = at.sync_add(1, true, OLD, [0xa1; 32]);
        at.clock.set(T0 + HOUR);
        at.sync_replace_with_reason(
            2,
            (old, Reason::ChangedOnDevice),
            at.first(),
            (NEW, [0xa2; 32]),
            Some((5, TEST_HEART_RATING)),
            false,
        );
        // An unrelated run completing must not prune the carried baseline before
        // first enable snapshots NEW.
        at.clock.set(T0 + 2 * HOUR);
        at.sync_add_item(3, false, at.second(), OTHER, [0xb1; 32], None);

        at.set_read_plays(true);
        at.clock.set(T0 + 3 * HOUR);
        let first = at.ingest(&[counters(NEW, 5, TEST_HEART_RATING)]);
        assert_eq!((first.plays, first.loves), (0, 0));
        assert!(!at.is_loved());
        assert_eq!(at.recording_plays(), 0);

        at.clock.set(T0 + 4 * HOUR);
        let next = at.ingest(&[counters(NEW, 6, TEST_HEART_RATING)]);
        assert_eq!((next.plays, next.loves), (1, 0));
        assert!(!at.is_loved());
    }

    // Variant 2: OldGone changed_on_device replace completed via retry Add
    // before any endpoint exists.
    {
        let at = rig();
        at.set_read_plays(false);
        let old = at.sync_add(1, true, OLD, [0xa1; 32]);
        at.clock.set(T0 + HOUR);
        let replace = at.replace_action(2, old, at.first(), Reason::ChangedOnDevice, [0xa2; 32]);
        at.issue_and_cut_off(2, replace, Some((5, TEST_HEART_RATING)));
        let doubts = at
            .library
            .sync_in_doubt(at.target, ObjectKeyKind::Persistent)
            .unwrap();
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

        at.clock.set(T0 + 2 * HOUR);
        let carry = at
            .library
            .pending_replace_carry(at.target, at.appearance_pid)
            .unwrap();
        assert_eq!(carry, Some((5, TEST_HEART_RATING)));
        at.sync_add_item(3, false, at.first(), NEW, [0xa2; 32], carry);
        at.clock.set(T0 + 3 * HOUR);
        at.sync_add_item(4, false, at.second(), OTHER, [0xb1; 32], None);

        at.set_read_plays(true);
        at.clock.set(T0 + 4 * HOUR);
        let first = at.ingest(&[counters(NEW, 5, TEST_HEART_RATING)]);
        assert_eq!((first.plays, first.loves), (0, 0));
        assert!(!at.is_loved());

        at.clock.set(T0 + 5 * HOUR);
        let next = at.ingest(&[counters(NEW, 6, TEST_HEART_RATING)]);
        assert_eq!((next.plays, next.loves), (1, 0));
    }
}

#[test]
fn deferred_unheart_clears_after_partial_read_once_missing_predecessor_closes() {
    const OLD: u128 = 0x1111_0001;
    const NEW: u128 = 0x2222_0001;
    let at = rig();
    let old = at.sync_add(1, true, OLD, [0xa1; 32]);
    at.clock.set(T0 + HOUR);
    let initial = at.ingest(&[counters(OLD, 2, TEST_HEART_RATING)]);
    assert_eq!((initial.plays, initial.loves), (2, 1));
    assert!(at.is_loved());

    at.set_read_plays(false);
    at.clock.set(T0 + 2 * HOUR);
    at.sync_replace_settled(
        2,
        old,
        at.first(),
        (NEW, [0xa2; 32]),
        Some((5, TEST_HEART_RATING)),
        true,
    );

    // Partial read sees only unhearted NEW at (6, 0) while OLD is still open
    // and unobserved, so OLD protects the love during this read.
    at.set_read_plays(true);
    at.clock.set(T0 + 3 * HOUR);
    let partial = at.ingest(&[counters(NEW, 6, 0)]);
    assert_eq!((partial.plays, partial.loves), (1, 0));
    assert!(at.is_loved());

    // Once OLD is confirmed missing, the next read of unchanged NEW recovers
    // OLD's 3 plays AND clears the deferred love.
    at.clock.set(T0 + 4 * HOUR);
    at.close_object(old, EndReason::Missing);
    let recovered = at.ingest(&[counters(NEW, 6, 0)]);
    assert_eq!((recovered.plays, recovered.loves), (3, 1));
    assert!(!at.is_loved());
    assert_eq!(at.recording_plays(), 6);

    at.clock.set(T0 + 5 * HOUR);
    let idle = at.ingest(&[counters(NEW, 6, 0)]);
    assert_eq!((idle.plays, idle.loves), (0, 0));
    assert!(!at.is_loved());
}

#[test]
fn first_enable_partial_read_of_old_copy_preserves_new_copy_play_after_cleanup() {
    const OLD: u128 = 0x1111_0001;
    const NEW: u128 = 0x2222_0001;
    const OTHER: u128 = 0x3333_0001;
    let at = rig();
    at.set_read_plays(false);
    let old = at.sync_add(1, true, OLD, [0xa1; 32]);
    at.clock.set(T0 + HOUR);
    at.sync_replace_settled(2, old, at.first(), (NEW, [0xa2; 32]), Some((5, 0)), true);

    // Partial first read observes only OLD at 6 (creating endpoint and
    // snapshotting OLD; NEW still has no snapshot).
    at.set_read_plays(true);
    at.clock.set(T0 + 2 * HOUR);
    let read_old = at.ingest(&[counters(OLD, 6, 0)]);
    assert_eq!((read_old.plays, read_old.loves), (6, 0));

    // Disable reads, remove OLD, and complete an unrelated sync run; cleanup
    // must keep the done Replace carry while live NEW has no snapshot yet.
    at.set_read_plays(false);
    at.clock.set(T0 + 3 * HOUR);
    at.close_object(old, EndReason::Removed);
    at.sync_add_item(3, false, at.second(), OTHER, [0xb1; 32], None);

    // Re-enable reads and observe NEW at 6: compares against carried 5 and
    // records NEW's independent play (total 7).
    at.set_read_plays(true);
    at.clock.set(T0 + 4 * HOUR);
    let read_new = at.ingest(&[counters(NEW, 6, 0)]);
    assert_eq!((read_new.plays, read_new.loves), (1, 0));
    assert_eq!(at.recording_plays(), 7);

    at.clock.set(T0 + 5 * HOUR);
    let idle = at.ingest(&[counters(NEW, 6, 0)]);
    assert_eq!((idle.plays, idle.loves), (0, 0));
}
