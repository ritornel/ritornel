//! History in `library.db`: ingest, derivation in the same transaction,
//! and the rebuild, which must give exactly what incremental ingest gave,
//! on every fixture and after the rule changes. See "Incremental updates and
//! rebuilds" in docs/internals/history.md.
//!
//! The fixtures are listens made up for the purpose, sent as the player
//! would send them, against the invented album of the player's tests.

use ritornel_store::{InvalidationSet, WriteScope};
mod external;

use std::path::PathBuf;
use std::sync::Arc;

use ritornel_domain::history::PlayRule;
use ritornel_history::test_helpers::{
    derived_history, exclude, ingest_listen_by, ingest_listen_unread, rebind,
    rebuild_history_between, rebuild_history_by, rederive_delivery,
};

use crate::Clock;
use ritornel_playback::test_helpers::{ALBUM, Track};
use ritornel_playback::{
    DeliveryOutcome, Destination, MAX_BACKOFF_MS, close_crashed_listens, deliver_listens_to,
    outbox_listens, undelivered_listens,
};

fn catalog(library: &LibraryStore, server: Id, tracks: &[Track]) -> (Vec<Id>, Vec<i64>) {
    ritornel_playback::test_helpers::try_catalog(library, server, tracks).unwrap()
}
use crate::testing::{CountingEntropy, FixedClock};
use crate::{
    CorrectionTargets, Error, Id, IngestOutcome, Ingested, LISTEN_RECORD_VERSION, LibraryStore,
    ListenRecord, Observations, PlayRow, Rebuilt, SendStamps, ServerIdentity, ServerStore,
    WriteRequest, ZonePeriodRow,
};

/// 2026-11-15 21:00:00 UTC.
const T0: i64 = 1_794_776_400_000;
const TODAY: crate::Today = crate::Today {
    now_ms: T0,
    year: 2026,
    month: 11,
    date: 20261115,
};
const MINUTE: i64 = 60_000;
const BOOT: Id = Id::from_bytes([0xb0; 16]);

/// The hub's clock, as the test sets it. The library's writer can be made
/// to read it later than everyone else, as if a write had waited that long
/// for the writer.
#[derive(Debug)]
struct HubClock {
    now: FixedClock,
    writer_lag_ms: std::sync::atomic::AtomicI64,
}

impl HubClock {
    fn set(&self, now_ms: i64) {
        self.now.set(now_ms);
    }
}

impl crate::Clock for HubClock {
    fn now_ms(&self) -> i64 {
        let lag = if std::thread::current().name() == Some("library.db writer") {
            self.writer_lag_ms.load(std::sync::atomic::Ordering::SeqCst)
        } else {
            0
        };
        self.now.now_ms() + lag
    }
}

/// A library with the invented album, and what a listen names of it.
struct Library {
    library: LibraryStore,
    clock: Arc<HubClock>,
    server: ServerIdentity,
    listener: Id,
    /// Each track's appearance, source item and asset.
    tracks: Vec<(Id, Id, Id)>,
    /// A file with no binding: its source item and asset.
    loose: (Id, Id),
}

fn library() -> Library {
    let clock = Arc::new(HubClock {
        now: FixedClock::at(T0),
        writer_lag_ms: std::sync::atomic::AtomicI64::new(0),
    });
    let entropy = Arc::new(CountingEntropy::default());
    let servers = ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let (server, _) = servers.ensure_identity("desk").unwrap();
    let (library, _) = LibraryStore::create_in_memory(
        &server,
        WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        },
        |_| String::new(),
        clock.clone(),
        entropy,
    )
    .unwrap();
    let (appearances, items) = catalog(&library, server.server_id, &ALBUM);
    let ids = |item: i64| -> (Id, Id) {
        library
            .read(|connection| {
                Ok(connection.query_row(
                    "SELECT si.public_uuid, aa.public_uuid FROM source_item si
                     JOIN source_item_revision sr ON sr.id = si.current_revision_id
                     JOIN audio_asset aa ON aa.id = sr.audio_asset_id WHERE si.id = ?1",
                    [item],
                    |row| Ok((Id::from_bytes(row.get(0)?), Id::from_bytes(row.get(1)?))),
                )?)
            })
            .unwrap()
    };
    let tracks = appearances
        .iter()
        .zip(&items)
        .map(|(appearance, item)| {
            let (source_item, asset) = ids(*item);
            (*appearance, source_item, asset)
        })
        .collect();
    // A file the resolver has not bound: its binding is taken away.
    let loose_item = *items.last().unwrap();
    library
        .write(
            WriteRequest {
                method: "test.unbind",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                write.connection().execute_batch(&format!(
                    "DELETE FROM placement WHERE source_item_id = {loose_item};"
                ))?;
                Ok(String::new())
            },
        )
        .unwrap();
    let loose = ids(loose_item);
    let listener = library.history().default_listener().unwrap().unwrap();
    Library {
        library,
        clock,
        server,
        listener,
        tracks,
        loose,
    }
}

/// A listen by one listener on a server, of an appearance, its file and that file's
/// sound, which is the invented album's track of this number.
pub(super) fn listen_of(
    key: u8,
    (listener, server): (Id, Id),
    (appearance, source_item, asset): (Id, Id, Id),
    track: usize,
    start: i64,
    played_ms: i64,
) -> ListenRecord {
    ListenRecord {
        record_version: LISTEN_RECORD_VERSION,
        observation_id: Id::from_bytes([key; 16]).into(),
        listener_id: listener.into(),
        actor_session_id: None,
        played_on_server_id: server.into(),
        track_id: appearance.into(),
        audio_asset_id: asset.into(),
        copy_kind: "master".to_owned(),
        player_id: None,
        hardware_kind: None,
        via: None,
        source_item_id: source_item.into(),
        source_revision_number: 1,
        started_at_ms: start,
        zone_name: Some("America/New_York".to_owned()),
        started_mono_ms: start - T0 + 1_000_000,
        boot_id: BOOT.into(),
        start_reason: "user_pick".to_owned(),
        continues_observation_id: None,
        start_position_ms: 0,
        track_duration_ms: ALBUM[track].length_ms,
        played_ms,
        heard_ranges: vec![[0, played_ms]],
        heard_ranges_approximate: false,
        max_position_ms: played_ms,
        seek_count: 0,
        pause_count: 0,
        end_position_ms: played_ms,
        end_reason: "finished".to_owned(),
        ended_at_ms: start + played_ms,
        handoff_mono_ms: None,
        ended_mono_ms: Some(start - T0 + 1_000_000 + played_ms),
        context_kind: "album".to_owned(),
        context_id: None,
        shuffle: false,
        output_name: None,
        platform: None,
    }
}

impl Library {
    /// A listen of track `track` (0 to 2), sent in the boot it was heard
    /// in, a minute after it ended.
    fn listen(&self, key: u8, track: usize, start: i64, played_ms: i64) -> ListenRecord {
        let who = (self.listener, self.server.server_id);
        listen_of(key, who, self.tracks[track], track, start, played_ms)
    }

    /// The stamps of `record` sent a minute after it ended, then.
    fn stamps(&self, record: &ListenRecord) -> SendStamps {
        let sent_at = record.ended_at_ms + MINUTE;
        self.clock.set(sent_at);
        SendStamps {
            sent_at_ms: sent_at,
            sent_mono_ms: record.started_mono_ms + (sent_at - record.started_at_ms),
            sent_boot: BOOT,
        }
    }

    fn send(&self, record: &ListenRecord, rule: PlayRule) -> Ingested {
        let stamps = self.stamps(record);
        ingest_listen_by(&self.library.history(), record, stamps, rule).unwrap()
    }

    /// As [`send`](Self::send), racing past the read that answers a listen
    /// sent again.
    fn send_unread(&self, record: &ListenRecord) -> Ingested {
        let stamps = self.stamps(record);
        ingest_listen_unread(&self.library.history(), record, stamps, PlayRule::CURRENT).unwrap()
    }

    fn rebuild(&self, rule: PlayRule, dry_run: bool) -> Rebuilt {
        let mut found = None;
        let answer = rebuild_history_by(
            &self.library.history(),
            WriteRequest {
                method: "history.rebuild",
                command: None,
                client: None,
            },
            dry_run,
            rule,
            |rebuilt| format!("{} {} {}", rebuilt.before, rebuilt.after, rebuilt.changed),
        )
        .unwrap();
        let numbers: Vec<i64> = answer.split(' ').map(|n| n.parse().unwrap()).collect();
        found.get_or_insert(Rebuilt {
            before: numbers[0],
            after: numbers[1],
            changed: numbers[2],
            revision: None,
        });
        found.unwrap()
    }

    fn count(&self, sql: &str) -> i64 {
        self.library
            .read(|connection| Ok(connection.query_row(sql, [], |row| row.get(0))?))
            .unwrap()
    }
}

/// The fixtures: each is the listens a run of the player could send.
fn fixtures(at: &Library) -> Vec<(&'static str, Vec<ListenRecord>)> {
    let mut forty = at.listen(1, 0, T0, 96_000);
    forty.end_reason = "next".to_owned();
    let sixty = at.listen(2, 1, T0 + 5 * MINUTE, 180_000);

    let mut crashed = at.listen(3, 1, T0 + 10 * MINUTE, 155_000);
    crashed.end_reason = "crash".to_owned();
    let mut resumed = at.listen(4, 1, T0 + 14 * MINUTE, 145_000);
    resumed.continues_observation_id = Some(crashed.observation_id);
    resumed.start_reason = "resume".to_owned();
    resumed.start_position_ms = 155_000;
    resumed.boot_id = Id::from_bytes([0xb1; 16]).into();
    resumed.started_mono_ms = 50;

    let repeats: Vec<ListenRecord> = (0..3)
        .map(|pass| {
            at.listen(
                5 + pass,
                0,
                T0 + (20 + 5 * i64::from(pass)) * MINUTE,
                240_000,
            )
        })
        .collect();

    let short = at.listen(8, 2, T0 + 40 * MINUTE, 25_000);

    let mut loose = at.listen(9, 0, T0 + 45 * MINUTE, 200_000);
    loose.source_item_id = at.loose.0.into();
    loose.audio_asset_id = at.loose.1.into();

    let mut fast = at.listen(10, 0, T0 + 50 * MINUTE + 60 * MINUTE, 200_000);
    fast.started_mono_ms = 2_000_000;

    let mut sets = vec![
        ("40 and 60 percent", vec![forty, sixty]),
        (
            "a crash and its resume",
            vec![crashed.clone(), resumed.clone()],
        ),
        ("the resume first", vec![resumed, crashed]),
        ("three repeats", repeats),
        ("a short track", vec![short]),
        ("a file with no binding", vec![loose]),
        ("a clock an hour fast", vec![fast]),
    ];
    let everything: Vec<ListenRecord> = sets
        .iter()
        .filter(|(name, _)| *name != "the resume first")
        .flat_map(|(_, listens)| listens.clone())
        .collect();
    sets.push(("everything", everything));
    sets
}

#[test]
fn a_full_rebuild_equals_what_ingest_derived_on_every_fixture() {
    let names: Vec<&str> = fixtures(&library()).iter().map(|(name, _)| *name).collect();
    for name in names {
        let at = library();
        let listens = fixtures(&at)
            .into_iter()
            .find(|(fixture, _)| *fixture == name)
            .unwrap()
            .1;
        for listen in &listens {
            assert!(
                matches!(at.send(listen, PlayRule::CURRENT), Ingested::Stored(_)),
                "{name}"
            );
        }
        let incremental = derived_history(&at.library.history()).unwrap();
        assert!(!incremental.is_empty(), "{name}");
        // A dry run finds nothing to change, and writes nothing.
        let revision = at.library.meta().unwrap().revision;
        let dry = at.rebuild(PlayRule::CURRENT, true);
        assert_eq!(
            (dry.changed, dry.before, dry.after),
            (0, incremental.len() as i64, incremental.len() as i64),
            "{name}"
        );
        assert_eq!(at.library.meta().unwrap().revision, revision, "{name}");
        let rebuilt = at.rebuild(PlayRule::CURRENT, false);
        assert_eq!(rebuilt.changed, 0, "{name}");
        assert_eq!(
            derived_history(&at.library.history()).unwrap(),
            incremental,
            "{name}"
        );
        assert!(!at.library.history().history_needs_rebuild().unwrap());
    }
}

#[test]
fn an_old_derived_zone_is_rebuilt_from_the_original_observation() {
    let at = library();
    let mut listen = at.listen(1, 0, T0, 60_000);
    listen.zone_name = Some("Invented/Harbour".into());
    at.send(&listen, PlayRule::CURRENT);
    let scoped = WriteRequest {
        method: "test.previous_derivation",
        command: None,
        client: None,
    }
    .scoped(WriteScope::NonCatalog, InvalidationSet::STATS);
    at.library.write(scoped, |write| {
        write.connection().execute("UPDATE play_event SET grouper_version = 1, zone_name = 'Invented/Harbour', zone_basis = 'captured'", [])?;
        Ok(String::new())
    }).unwrap();
    assert!(at.library.history().history_needs_rebuild().unwrap());
    at.rebuild(PlayRule::CURRENT, false);
    assert_eq!(
        at.count("SELECT count(*) FROM play_event WHERE zone_basis = 'none' AND zone_name IS NULL"),
        1
    );
    assert!(!at.library.history().history_needs_rebuild().unwrap());
}

#[test]
fn plays_of_two_rules_need_a_rebuild() {
    let rule = |version| PlayRule {
        version,
        ..PlayRule::CURRENT
    };
    let now = PlayRule::CURRENT;
    let (older, newer) = (rule(now.version - 1), rule(now.version + 1));
    // A start looks at the first and the last play, and a scan at every one.
    for (rules, start_sees) in [
        ([older, now, now], true),
        ([now, now, older], true),
        ([newer, now, now], true),
        ([now, now, newer], true),
        ([now, older, now], false),
    ] {
        let at = library();
        for (n, rule) in (1_u8..).zip(rules) {
            let start = T0 + i64::from(n) * 5 * MINUTE;
            at.send(&at.listen(n, 0, start, 180_000), rule);
        }
        let history = at.library.history();
        assert_eq!(history.history_needs_rebuild().unwrap(), start_sees);
        assert!(history.any_play_needs_rebuild().unwrap());
        at.rebuild(PlayRule::CURRENT, false);
        assert!(!history.any_play_needs_rebuild().unwrap());
    }
}

#[test]
fn rebuild_that_mends_a_rating_tells_ratings() {
    use ritornel_contract::LibraryChange::{Ratings, Stats};

    let at = library();
    at.send(&at.listen(1, 0, T0, 180_000), PlayRule::CURRENT);
    let stray = WriteRequest {
        method: "test.stray_rating",
        command: None,
        client: None,
    }
    .scoped(WriteScope::NonCatalog, InvalidationSet::RATINGS);
    let strayed = at
        .library
        .write(stray, |write| {
            let rows = write
                .connection()
                .execute("UPDATE listener_recording_state SET rating = 60", [])?;
            Ok(rows.to_string())
        })
        .unwrap();
    assert_eq!(strayed.result_json, "1");
    let told = crate::testing::told(&at.library);
    at.rebuild(PlayRule::CURRENT, false);
    let told = told.since();
    assert_eq!(
        told.last(),
        Some(&("history.rebuild", vec![Stats, Ratings]))
    );
}

#[test]
fn after_the_rule_is_bumped_a_rebuild_equals_ingest_under_the_new_rule() {
    // A stricter rule, for the test: three quarters of the track.
    let v2 = PlayRule {
        version: PlayRule::CURRENT.version + 1,
        share_numerator: 3,
        share_denominator: 4,
        ..PlayRule::CURRENT
    };
    let everything = |at: &Library| fixtures(at).pop().unwrap().1;

    let bumped = library();
    for listen in everything(&bumped) {
        bumped.send(&listen, PlayRule::CURRENT);
    }
    let before = derived_history(&bumped.library.history()).unwrap();
    let dry = bumped.rebuild(v2, true);
    assert!(dry.changed > 0);
    let rebuilt = bumped.rebuild(v2, false);
    assert_eq!(rebuilt.changed, before.len() as i64);
    // The 60% listen counted under the rule in force and does not under
    // the stricter one.
    assert_eq!(
        bumped.count(&format!(
            "SELECT count(*) FROM play_event WHERE play_rule_version = {}",
            v2.version
        )),
        before.len() as i64
    );
    assert!(bumped.library.history().history_needs_rebuild().unwrap());

    let fresh = library();
    for listen in everything(&fresh) {
        fresh.send(&listen, v2);
    }
    assert_eq!(
        derived_history(&bumped.library.history()).unwrap(),
        derived_history(&fresh.library.history()).unwrap()
    );
}

#[test]
fn a_listen_of_40_percent_is_stored_and_does_not_count_and_one_of_60_percent_counts() {
    let at = library();
    let (_, listens) = fixtures(&at).into_iter().next().unwrap();
    for listen in &listens {
        at.send(listen, PlayRule::CURRENT);
    }
    let plays = at
        .library
        .history()
        .recent_plays(at.listener, 10, None)
        .unwrap();
    let judged: Vec<(i64, bool, &str)> = plays
        .iter()
        .map(|play| (play.played_ms.unwrap(), play.counts, play.outcome.as_str()))
        .collect();
    assert_eq!(
        judged,
        [(180_000, true, "listened"), (96_000, false, "skipped")]
    );
    assert_eq!(at.count("SELECT count(*) FROM history_observation"), 2);
    assert_eq!(
        at.count("SELECT count(*) FROM history_observation WHERE kind = 'capture'"),
        2
    );
}

#[test]
fn a_listen_sent_again_writes_once_and_one_with_another_payload_is_kept_as_a_conflict() {
    let at = library();
    let listen = at.listen(1, 0, T0, 200_000);
    assert!(matches!(
        at.send(&listen, PlayRule::CURRENT),
        Ingested::Stored(_)
    ));
    let revision = at.library.meta().unwrap().revision;
    // Stamped afresh, the same listen is the same listen, and one that raced
    // past the read is rolled back.
    assert_eq!(at.send(&listen, PlayRule::CURRENT), Ingested::Duplicate);
    assert_eq!(at.send_unread(&listen), Ingested::Duplicate);
    assert_eq!(at.library.meta().unwrap().revision, revision);
    let mut other = listen.clone();
    other.played_ms = 1;
    assert_eq!(at.send(&other, PlayRule::CURRENT), Ingested::Conflict);
    assert_eq!(at.count("SELECT count(*) FROM history_observation"), 1);
    assert_eq!(at.count("SELECT count(*) FROM history_ingest_conflict"), 1);
    assert_eq!(at.count("SELECT count(*) FROM play_event"), 1);
}

#[test]
fn retry_with_other_capture_words_conflicts() {
    use ritornel_contract::Platform;
    use ritornel_store::history_record::{CaptureHardwareKind, CapturePlayedVia};

    let at = library();
    let mut stored = at.listen(4, 0, T0, 200_000);
    stored.hardware_kind = Some(CaptureHardwareKind::Other);
    stored.via = Some(CapturePlayedVia::Other);
    stored.output_name = Some("Built-in".to_owned());
    stored.platform = Some(Platform::Mac);
    assert!(matches!(
        at.send(&stored, PlayRule::CURRENT),
        Ingested::Stored(_)
    ));

    let mut retry_usb = stored.clone();
    retry_usb.via = Some(CapturePlayedVia::Usb);
    assert_eq!(at.send(&retry_usb, PlayRule::CURRENT), Ingested::Conflict);

    let mut retry_bt = stored.clone();
    retry_bt.via = Some(CapturePlayedVia::Bluetooth);
    assert_eq!(at.send(&retry_bt, PlayRule::CURRENT), Ingested::Conflict);

    let mut retry_headphones = stored;
    retry_headphones.hardware_kind = Some(CaptureHardwareKind::Headphones);
    assert_eq!(
        at.send(&retry_headphones, PlayRule::CURRENT),
        Ingested::Conflict
    );
    assert_eq!(at.count("SELECT count(*) FROM history_ingest_conflict"), 3);
}

#[test]
fn minted_observations_keep_their_own_id_as_public_id() {
    let at = library();
    at.send(&at.listen(6, 0, T0, 200_000), PlayRule::CURRENT);
    let capture = at.count("SELECT id FROM history_observation WHERE kind = 'capture'");
    at.library
        .write(
            WriteRequest {
                method: "test.exclude",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                exclude(write, &[capture], "a test", None, PlayRule::CURRENT)?;
                Ok(String::new())
            },
        )
        .unwrap();
    let minted = "FROM history_observation WHERE kind IN ('capture', 'adjustment')";
    assert_eq!(at.count(&format!("SELECT count(*) {minted}")), 2);
    assert_eq!(
        at.count(&format!(
            "SELECT count(*) {minted} AND public_uuid IS NOT external_key"
        )),
        0
    );
    // The adjustment's record says only what it says.
    let record: String = at
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT record FROM history_observation WHERE kind = 'adjustment'",
                [],
                ritornel_store::sql_row::scalar,
            )?)
        })
        .unwrap();
    assert_eq!(record, r#"{"type":"exclude","note":"a test"}"#);
}

#[test]
fn capture_id_held_at_another_endpoint_is_a_command_mismatch() {
    let at = library();
    let listen = at.listen(7, 0, T0, 200_000);
    assert!(matches!(
        at.send(&listen, PlayRule::CURRENT),
        Ingested::Stored(_)
    ));
    let mut elsewhere = listen.clone();
    elsewhere.played_on_server_id = Id::from_bytes([0xab; 16]).into();
    at.library
        .register_server(elsewhere.played_on_server_id.into(), "Room", None)
        .unwrap();
    let stamps = at.stamps(&elsewhere);
    let refused = ingest_listen_by(&at.library.history(), &elsewhere, stamps, PlayRule::CURRENT);
    assert!(
        matches!(
            refused,
            Err(Error::CommandMismatch { command }) if command == listen.observation_id.into()
        ),
        "{refused:?}"
    );
    assert_eq!(at.count("SELECT count(*) FROM history_observation"), 1);
    assert_eq!(at.count("SELECT count(*) FROM history_ingest_conflict"), 0);
}

#[test]
fn a_listen_whose_source_item_has_no_assignment_gives_an_unbound_play_that_binds_later() {
    let at = library();
    // The queued track, bound track and recording all have different credits.
    crate::invent::testing::tamper(
        &at.library,
        "INSERT INTO artist_credit (display_text, rev) VALUES ('Low Lanterns', 1);
         UPDATE track SET display_artist_credit_id = last_insert_rowid()
         WHERE display_title = 'Paper Kites';
         INSERT INTO artist_credit (display_text, rev) VALUES ('Amber Window', 1);
         UPDATE track SET display_artist_credit_id = last_insert_rowid()
         WHERE display_title = 'Salt Road';",
    );
    let check_artist = |play: &PlayRow, artist: &str| {
        assert_eq!(play.artist.as_deref(), Some(artist));
        let stream = at
            .library
            .history()
            .history_stream(at.listener, TODAY)
            .unwrap();
        assert_eq!(stream.total, [1]);
        assert_eq!(stream.artists, [artist]);
    };
    let mut loose = at.listen(1, 0, T0, 200_000);
    loose.source_item_id = at.loose.0.into();
    loose.audio_asset_id = at.loose.1.into();
    at.send(&loose, PlayRule::CURRENT);
    let [play] = at
        .library
        .history()
        .recent_plays(at.listener, 10, None)
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!((play.recording, play.appearance), (None, None));
    assert!(play.counts);
    // It shows the track that was queued.
    assert_eq!(play.title.as_deref(), Some("Paper Kites"));
    check_artist(&play, "Low Lanterns");
    // Once the item is bound, the play follows it.
    let (appearance, item) = (at.tracks[3].0, at.loose.0);
    at.library
        .write(
            WriteRequest {
                method: "test.bind",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                write.connection().execute(
                    "INSERT INTO placement (source_item_id, recording_id, track_id, method, rev)
                     SELECT si.id, ta.recording_id, ta.id, 'new', ?3
                     FROM source_item si, track ta
                     WHERE si.public_uuid = ?1 AND ta.public_uuid = ?2",
                    (item.as_bytes(), appearance.as_bytes(), write.rev()),
                )?;
                rebind(write)?;
                Ok(String::new())
            },
        )
        .unwrap();
    let [play] = at
        .library
        .history()
        .recent_plays(at.listener, 10, None)
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(play.appearance, Some(appearance));
    assert_eq!(play.title.as_deref(), Some("Salt Road"));
    check_artist(&play, "Amber Window");
    // And a rebuild agrees.
    let incremental = derived_history(&at.library.history()).unwrap();
    assert_eq!(at.rebuild(PlayRule::CURRENT, false).changed, 0);
    assert_eq!(derived_history(&at.library.history()).unwrap(), incremental);
}

#[test]
fn an_excluded_play_is_kept_and_marked_and_a_rebuild_keeps_it_excluded() {
    let at = library();
    let listen = at.listen(1, 0, T0, 200_000);
    at.send(&listen, PlayRule::CURRENT);
    // An exclude correction, written as the correction call will write it.
    let (server, key) = (at.server.server_id, listen.observation_id);
    at.library
        .write(
            WriteRequest {
                method: "test.exclude",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::STATS),
            move |write| {
                let connection = write.connection();
                connection.execute(
                    "INSERT INTO history_observation
                       (public_uuid, endpoint_id, external_key, kind, listener_id, captured_at_ms,
                        received_at_ms, zone_basis, record_version, record, ingested_at_revision,
                        rev)
                     VALUES (randomblob(16),
                             (SELECT id FROM history_endpoint WHERE kind = 'manual'),
                             x'0c', 'adjustment', 1, 0, 0, 'none', 1, '{\"type\":\"exclude\"}',
                             ?1, ?1)",
                    [write.rev()],
                )?;
                let correction = connection.last_insert_rowid();
                connection.execute(
                    "INSERT INTO history_adjustment (observation_id, verb, rev)
                     VALUES (?1, 'exclude', ?2)",
                    (correction, write.rev()),
                )?;
                connection.execute(
                    "INSERT INTO history_adjustment_target
                       (adjustment_id, target_observation_id, rev)
                     SELECT ?1, o.id, ?3 FROM history_observation o
                     JOIN history_endpoint e ON e.id = o.endpoint_id
                     JOIN server s ON s.id = e.server_id
                     WHERE s.public_uuid = ?2 AND o.external_key = ?4",
                    (correction, server.as_bytes(), write.rev(), key.as_bytes()),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    // A correction triggers a derive; here the rebuild is that derive.
    assert_eq!(at.rebuild(PlayRule::CURRENT, false).changed, 1);
    let [play] = at
        .library
        .history()
        .recent_plays(at.listener, 10, None)
        .unwrap()
        .try_into()
        .unwrap();
    assert!(play.excluded && play.counts);
    let stream = at
        .library
        .history()
        .history_stream(at.listener, TODAY)
        .unwrap();
    assert!(stream.total.is_empty());
    assert_eq!(stream.days_left_out, 0);
    assert_eq!(
        at.count("SELECT count(*) FROM play_event WHERE counts = 1 AND excluded = 0"),
        0
    );
    assert_eq!(at.rebuild(PlayRule::CURRENT, false).changed, 0);
}

#[test]
fn stream_uses_the_play_local_month_even_before_the_hub_reaches_it() {
    let at = library();
    at.send(&at.listen(1, 0, T0, 200_000), PlayRule::CURRENT);
    // November 30 at 23:30 UTC is already December in Berlin.
    let start = T0 + (15 * 24 * 60 + 150) * MINUTE;
    let mut late = at.listen(2, 1, start, 200_000);
    late.zone_name = Some("Europe/Berlin".into());
    at.send(&late, PlayRule::CURRENT);
    let history = at.library.history();
    let before_play = crate::Today {
        now_ms: start - MINUTE,
        date: 20261130,
        ..TODAY
    };
    let november = crate::Today {
        now_ms: start + 10 * MINUTE,
        date: 20261130,
        ..TODAY
    };
    let december = crate::Today {
        now_ms: start + 31 * MINUTE,
        month: 12,
        date: 20261201,
        ..TODAY
    };
    assert_eq!(
        history
            .plays_on_this_day(at.listener, 1201, november.now_ms)
            .unwrap()
            .len(),
        1
    );
    let totals = |day| history.history_stream(at.listener, day).unwrap().total;
    assert_eq!(totals(before_play), [1]);
    assert_eq!(totals(november), [1, 1]);
    assert_eq!(totals(december), [1, 1]);
}

#[test]
fn on_this_day_reads_the_plays_that_count_on_that_month_and_day_of_any_year() {
    let at = library();
    let last_year = at.listen(1, 0, T0 - 365 * 24 * 60 * MINUTE, 200_000);
    let today = at.listen(2, 1, T0, 200_000);
    let mut skipped = at.listen(3, 0, T0 + MINUTE * 10, 10_000);
    skipped.end_reason = "next".to_owned();
    let tomorrow = at.listen(4, 0, T0 + 24 * 60 * MINUTE, 200_000);
    for listen in [&last_year, &today, &skipped, &tomorrow] {
        at.send(listen, PlayRule::CURRENT);
    }
    let plays = at
        .library
        .history()
        .plays_on_this_day(at.listener, 1115, T0 + 48 * 60 * MINUTE)
        .unwrap();
    let dates: Vec<Option<i64>> = plays.iter().map(|play| play.local_date).collect();
    assert_eq!(dates, [Some(20_261_115), Some(20_251_115)]);
    assert_eq!(plays[0].listens.len(), 1);
    assert_eq!(
        plays[0].listens[0].listen_id,
        Id::from(today.observation_id)
    );
}

#[test]
fn a_listen_that_names_what_the_library_does_not_hold_is_refused_and_nothing_is_written() {
    let at = library();
    let mut wrong = at.listen(1, 0, T0, 200_000);
    wrong.source_revision_number = 7;
    let refused = at.library.history().ingest_listen(
        &wrong,
        SendStamps {
            sent_at_ms: T0,
            sent_mono_ms: 1,
            sent_boot: BOOT,
        },
        None,
    );
    assert!(matches!(refused, Err(Error::BadListen(_))), "{refused:?}");
    wrong.source_revision_number = 1;
    wrong.end_reason = "fell asleep".to_owned();
    let refused = at.library.history().ingest_listen(
        &wrong,
        SendStamps {
            sent_at_ms: T0,
            sent_mono_ms: 1,
            sent_boot: BOOT,
        },
        None,
    );
    assert!(matches!(refused, Err(Error::BadListen(_))), "{refused:?}");
    assert_eq!(at.count("SELECT count(*) FROM history_observation"), 0);
}

#[test]
fn listen_with_negative_position_length_or_count_is_refused() {
    let at = library();
    let negative: [fn(&mut ListenRecord); 5] = [
        |listen| listen.start_position_ms = -1,
        |listen| listen.track_duration_ms = -1,
        |listen| listen.played_ms = -1,
        |listen| listen.pause_count = -1,
        |listen| listen.heard_ranges = vec![[-5, 10]],
    ];
    for make in negative {
        let mut wrong = at.listen(1, 0, T0, 200_000);
        make(&mut wrong);
        let refused = at.library.history().ingest_listen(
            &wrong,
            SendStamps {
                sent_at_ms: T0,
                sent_mono_ms: 1,
                sent_boot: BOOT,
            },
            None,
        );
        assert!(matches!(refused, Err(Error::BadListen(_))), "{refused:?}");
    }
    assert_eq!(at.count("SELECT count(*) FROM history_observation"), 0);
}

#[test]
fn capture_context_id_of_another_kind_is_refused() {
    let at = library();
    let named = Id::from_bytes([0x5c; 16]);
    for (kind, context_id) in [
        ("album", crate::ContextId::Artist(named.into())),
        ("artist", crate::ContextId::Release(named.into())),
        ("manual", crate::ContextId::Release(named.into())),
    ] {
        let mut wrong = at.listen(1, 0, T0, 200_000);
        wrong.context_kind = kind.to_owned();
        wrong.context_id = Some(context_id);
        let refused = at.library.history().ingest_listen(
            &wrong,
            SendStamps {
                sent_at_ms: T0,
                sent_mono_ms: 1,
                sent_boot: BOOT,
            },
            None,
        );
        assert!(
            matches!(refused, Err(Error::BadListen(_))),
            "{kind}: {refused:?}"
        );
    }
    assert_eq!(at.count("SELECT count(*) FROM history_observation"), 0);
}

#[test]
fn capture_sent_again_with_a_context_id_of_another_kind_is_refused_not_a_conflict() {
    let at = library();
    let listen = at.listen(1, 0, T0, 200_000);
    assert!(matches!(
        at.send(&listen, PlayRule::CURRENT),
        Ingested::Stored(_)
    ));
    let mut malformed = listen.clone();
    malformed.context_kind = "manual".to_owned();
    malformed.context_id = Some(crate::ContextId::Release(Id::from_bytes([0x5c; 16]).into()));
    let refused = at.library.history().ingest_listen(
        &malformed,
        SendStamps {
            sent_at_ms: T0,
            sent_mono_ms: 1,
            sent_boot: BOOT,
        },
        None,
    );
    assert!(matches!(refused, Err(Error::BadListen(_))), "{refused:?}");
    assert_eq!(at.count("SELECT count(*) FROM history_ingest_conflict"), 0);
    assert_eq!(at.count("SELECT count(*) FROM history_observation"), 1);
}

#[test]
fn listen_sent_again_is_duplicate_whatever_order_its_record_keeps() {
    let at = library();
    let listen = at.listen(1, 0, T0, 200_000);
    assert!(matches!(
        at.send(&listen, PlayRule::CURRENT),
        Ingested::Stored(_)
    ));
    // Stored with its fields in another order, as an imported library may
    // hold it.
    at.library
        .write(
            WriteRequest {
                method: "test.reorder",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::STATS),
            |write| {
                let connection = write.connection();
                let record: String =
                    connection.query_row("SELECT record FROM history_observation", [], |row| {
                        row.get(0)
                    })?;
                let sorted = serde_json::from_str::<serde_json::Value>(&record)?.to_string();
                assert_ne!(sorted, record);
                connection.execute_batch("DROP TRIGGER history_observation_no_update")?;
                connection.execute("UPDATE history_observation SET record = ?1", [sorted])?;
                Ok(String::new())
            },
        )
        .unwrap();
    // Answered from a read, taking no revision, and no staged resume of it
    // is another record to forget.
    let revision = at.library.meta().unwrap().revision;
    assert_eq!(at.send(&listen, PlayRule::CURRENT), Ingested::Duplicate);
    assert_eq!(at.send_unread(&listen), Ingested::Duplicate);
    assert_eq!(at.library.meta().unwrap().revision, revision);
    assert!(!at.library.history().holds_another_record(&listen).unwrap());
    assert_eq!(at.count("SELECT count(*) FROM history_ingest_conflict"), 0);
}

#[test]
fn unknown_stored_end_reason_fails_rebuild_naming_row_and_field() {
    let at = library();
    let listen = at.listen(1, 0, T0, 200_000);
    at.send(&listen, PlayRule::CURRENT);
    // As a newer server might have kept it.
    at.library
        .write(
            WriteRequest {
                method: "test.later_word",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::STATS),
            |write| {
                let connection = write.connection();
                let record: String =
                    connection.query_row("SELECT record FROM history_observation", [], |row| {
                        row.get(0)
                    })?;
                let mut later = serde_json::from_str::<serde_json::Value>(&record)?;
                later["endReason"] = "later_reason".into();
                connection.execute_batch("DROP TRIGGER history_observation_no_update")?;
                connection.execute(
                    "UPDATE history_observation SET record = ?1",
                    [later.to_string()],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    let observation = at.count("SELECT id FROM history_observation");
    let refused = at
        .library
        .history()
        .rebuild_history(
            WriteRequest {
                method: "history.rebuild",
                command: None,
                client: None,
            },
            false,
            |rebuilt| rebuilt.changed.to_string(),
        )
        .unwrap_err()
        .to_string();
    let named = format!("history_observation {observation} record.endReason holds `later_reason`");
    assert!(refused.contains(&named), "{refused}");
}

#[test]
fn what_the_sender_knew_of_its_own_date_is_kept_on_the_observation() {
    let at = library();
    let mut fast = at.listen(1, 0, T0 + 4 * 60 * MINUTE, 200_000);
    fast.started_mono_ms = 77;
    at.send(&fast, PlayRule::CURRENT);
    let row: (String, Option<String>, i64, i64, i64, i64) = at
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT zone_basis, zone_name, utc_offset_minutes, local_date_ymd, local_hour,
                        clock_skew_ms
                 FROM history_observation",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )?)
        })
        .unwrap();
    // 01:00 UTC on the 16th is 20:00 on the 15th in New York.
    assert_eq!(
        row,
        (
            "captured".to_owned(),
            Some("America/New_York".to_owned()),
            -300,
            20_261_115,
            20,
            0
        )
    );
}

/// A file scanned, listened to, then retagged and scanned again: the
/// resolver gives it a new appearance, and the play moves with it in the
/// resolver's own transaction, as a rebuild would put it.
#[test]
fn a_play_follows_its_file_when_a_rescan_binds_the_file_elsewhere() {
    let mut rig = crate::scan_tests::Rig::new();
    rig.put("Moss Arcade/Tin Weather/02 Paper Kites.flac", "a.flac");
    rig.scan();
    let library = &rig.library;
    let (source_item, asset, appearance, hub): (Id, Id, Id, Id) = library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT si.public_uuid, aa.public_uuid, ta.public_uuid,
                        (SELECT s.public_uuid FROM server s
                         JOIN library_meta m ON m.hub_server_id = s.id)
                 FROM source_item si
                 JOIN source_item_revision sr ON sr.id = si.current_revision_id
                 JOIN audio_asset aa ON aa.id = sr.audio_asset_id
                 JOIN placement a ON a.source_item_id = si.id
                 JOIN track ta ON ta.id = a.track_id",
                [],
                |row| {
                    Ok((
                        Id::from_bytes(row.get(0)?),
                        Id::from_bytes(row.get(1)?),
                        Id::from_bytes(row.get(2)?),
                        Id::from_bytes(row.get(3)?),
                    ))
                },
            )?)
        })
        .unwrap();
    let listener = library.history().default_listener().unwrap().unwrap();
    let record = ListenRecord {
        record_version: LISTEN_RECORD_VERSION,
        observation_id: Id::from_bytes([0x71; 16]).into(),
        listener_id: listener.into(),
        actor_session_id: None,
        played_on_server_id: hub.into(),
        track_id: appearance.into(),
        audio_asset_id: asset.into(),
        copy_kind: "master".to_owned(),
        player_id: None,
        hardware_kind: None,
        via: None,
        source_item_id: source_item.into(),
        source_revision_number: 1,
        started_at_ms: T0,
        zone_name: Some("America/New_York".to_owned()),
        started_mono_ms: 1_000,
        boot_id: BOOT.into(),
        start_reason: "user_pick".to_owned(),
        continues_observation_id: None,
        start_position_ms: 0,
        track_duration_ms: 500,
        played_ms: 500,
        heard_ranges: vec![[0, 500]],
        heard_ranges_approximate: false,
        max_position_ms: 500,
        seek_count: 0,
        pause_count: 0,
        end_position_ms: 500,
        end_reason: "finished".to_owned(),
        ended_at_ms: T0 + 500,
        handoff_mono_ms: None,
        ended_mono_ms: Some(1_500),
        context_kind: "album".to_owned(),
        context_id: None,
        shuffle: false,
        output_name: None,
        platform: None,
    };
    let stamps = SendStamps {
        sent_at_ms: T0 + 1_000,
        sent_mono_ms: 2_000,
        sent_boot: BOOT,
    };
    assert!(matches!(
        rig.library
            .history()
            .ingest_listen(&record, stamps, None)
            .unwrap(),
        Ingested::Stored(_)
    ));
    let shown = |rig: &crate::scan_tests::Rig| {
        let [play] = rig
            .library
            .history()
            .recent_plays(listener, 10, None)
            .unwrap()
            .try_into()
            .unwrap();
        (play.appearance, play.title)
    };
    assert_eq!(
        shown(&rig),
        (Some(appearance), Some("Paper Kites".to_owned()))
    );

    rig.put(
        "Moss Arcade/Tin Weather/02 Paper Kites.flac",
        "a.retagged.flac",
    );
    rig.scan();
    let (moved_to, title) = shown(&rig);
    assert_ne!(moved_to, Some(appearance));
    assert!(moved_to.is_some());
    assert_eq!(title.as_deref(), Some("Another Name Entirely"));
    // What the resolver's transaction left is what a rebuild derives.
    let incremental = derived_history(&rig.library.history()).unwrap();
    rig.library
        .history()
        .rebuild_history(
            WriteRequest {
                method: "history.rebuild",
                command: None,
                client: None,
            },
            false,
            |rebuilt| rebuilt.changed.to_string(),
        )
        .map(|changed| assert_eq!(changed, "0"))
        .unwrap();
    assert_eq!(
        derived_history(&rig.library.history()).unwrap(),
        incremental
    );
}

#[test]
fn a_wait_for_the_writer_is_added_neither_to_a_plays_date_nor_to_the_senders_skew() {
    let at = library();
    let record = at.listen(1, 0, T0, 200_000);
    // The ingest waits a minute for the library's writer.
    at.clock
        .writer_lag_ms
        .store(MINUTE, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        at.send(&record, PlayRule::CURRENT),
        Ingested::Stored(_)
    ));
    let sent_at = record.ended_at_ms + MINUTE;
    let (received, skew): (i64, i64) = at
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT received_at_ms, clock_skew_ms FROM history_observation",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!((received, skew), (sent_at, 0));
    let plays = at
        .library
        .history()
        .recent_plays(at.listener, 10, None)
        .unwrap();
    assert_eq!(
        (plays[0].at_ms, plays[0].clock_basis.as_str()),
        (Some(T0), "hub_age")
    );
}

#[test]
fn recent_history_pages_through_plays_that_share_an_instant() {
    let at = library();
    // Two plays that began in the same millisecond, and one before them.
    at.send(&at.listen(1, 0, T0, 200_000), PlayRule::CURRENT);
    at.send(&at.listen(2, 1, T0, 200_000), PlayRule::CURRENT);
    at.send(
        &at.listen(3, 2, T0 - 10 * MINUTE, 20_000),
        PlayRule::CURRENT,
    );
    let all = at
        .library
        .history()
        .recent_plays(at.listener, 10, None)
        .unwrap();
    assert_eq!(all.len(), 3);
    // A page at a time, each from where the last one ended.
    let mut paged = Vec::new();
    let mut before = None;
    loop {
        let page = at
            .library
            .history()
            .recent_plays(at.listener, 1, before)
            .unwrap();
        let Some(last) = page.last() else {
            break;
        };
        before = Some(last.cursor());
        paged.extend(page);
        assert!(paged.len() <= 3, "a page came round again");
    }
    let ids = |plays: &[crate::PlayRow]| plays.iter().map(|play| play.play_id).collect::<Vec<_>>();
    assert_eq!(ids(&paged), ids(&all));
}

#[test]
fn recent_history_pages_across_dated_to_undated_boundary() {
    let at = library();
    at.send(&at.listen(1, 0, T0, 200_000), PlayRule::CURRENT);
    at.send(&at.listen(2, 1, T0, 200_000), PlayRule::CURRENT);
    at.send(
        &at.listen(3, 2, T0 - 10 * MINUTE, 200_000),
        PlayRule::CURRENT,
    );
    // Insert three undated plays directly into play_event so we can page across
    // the dated -> undated boundary and within the undated tail.
    let listener = at.listener;
    at.library
        .write(
            WriteRequest {
                method: "test.undated",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::STATS),
            move |write| {
                let conn = write.connection();
                let listener_row: i64 = conn.query_row(
                    "SELECT id FROM listener WHERE public_uuid = ?1",
                    [listener.as_bytes()],
                    |row| row.get(0),
                )?;
                for b in [0x10_u8, 0x20, 0x30] {
                    conn.execute(
                        "INSERT INTO play_event
                           (public_uuid, listener_id, event_at_ms, time_anchor, clock_basis,
                            zone_basis, calendar_basis, evidence_class, outcome, counts,
                            count_basis, play_rule_version, grouper_version, excluded, is_ours,
                            rev)
                         VALUES (?1, ?2, NULL, 'none', 'none', 'none', 'none', 'observed',
                                 'listened', 1, 'source_verdict', 1, 6, 0, 0, ?3)",
                        ([b; 16].as_slice(), listener_row, write.rev()),
                    )?;
                }
                Ok("{}".to_owned())
            },
        )
        .unwrap();

    assert!(
        at.library
            .history()
            .recent_plays(at.listener, 0, None)
            .unwrap()
            .is_empty()
    );
    let all = at
        .library
        .history()
        .recent_plays(at.listener, 20, None)
        .unwrap();
    assert_eq!(all.len(), 6);
    assert!(all[..3].iter().all(|p| p.at_ms.is_some()));
    assert!(all[3..].iter().all(|p| p.at_ms.is_none()));

    // Page size 2 forces page 2 to span the last dated play and first undated
    // play (top-up branch), and page 3 to use the undated-only cursor branch.
    let mut paged = Vec::new();
    let mut before = None;
    loop {
        let page = at
            .library
            .history()
            .recent_plays(at.listener, 2, before)
            .unwrap();
        let Some(last) = page.last() else {
            break;
        };
        before = Some(last.cursor());
        paged.extend(page);
        assert!(paged.len() <= 6, "a page came round again");
    }
    let ids = |plays: &[crate::PlayRow]| plays.iter().map(|play| play.play_id).collect::<Vec<_>>();
    assert_eq!(ids(&paged), ids(&all));
}

/// Listens a build that kept no monotonic clock at a checkpoint or an end
/// staged, as a database from then still holds them: a crash it left open,
/// with no clock reading at its last checkpoint, its resume in the next
/// boot and a listen of its own, both closed and waiting for the hub with
/// no end clock. The next run closes the open one as a crash, and all three
/// are delivered. They reach the library with no end clock, as every listen
/// it took from such a build has, and make the plays they made then.
#[test]
fn listens_staged_with_no_clock_readings_are_closed_delivered_and_make_the_plays_they_did() {
    let at = library();
    let servers =
        ServerStore::open_in_memory(at.clock.clone(), Arc::new(CountingEntropy::default()))
            .unwrap();
    let (crash, resume, whole) = (
        Id::from_bytes([0xe3; 16]),
        Id::from_bytes([0xe4; 16]),
        Id::from_bytes([0xe5; 16]),
    );
    let (second, first) = (at.tracks[1], at.tracks[0]);
    let (listener, server) = (at.listener, at.server.server_id);
    let (boot, next_boot) = (BOOT, Id::from_bytes([0xb1; 16]));
    struct Old {
        listen: Id,
        track: (Id, Id, Id),
        length: i64,
        boot: Id,
        continues: Option<Id>,
        start: i64,
        mono: i64,
        from: i64,
        heard: i64,
        /// None for the one left open.
        end_reason: Option<&'static str>,
    }
    let listens = [
        Old {
            listen: crash,
            track: second,
            length: 300_000,
            boot,
            continues: None,
            start: T0,
            mono: 1_600_000,
            from: 0,
            heard: 155_000,
            end_reason: None,
        },
        Old {
            listen: resume,
            track: second,
            length: 300_000,
            boot: next_boot,
            continues: Some(crash),
            start: T0 + 240_000,
            mono: 50,
            from: 155_000,
            heard: 145_000,
            end_reason: Some("finished"),
        },
        Old {
            listen: whole,
            track: first,
            length: 240_000,
            boot,
            continues: None,
            start: T0 + 600_000,
            mono: 2_200_000,
            from: 0,
            heard: 240_000,
            end_reason: Some("finished"),
        },
    ];
    servers
        .transact(move |transaction, _, _| {
            for old in listens {
                let (appearance, item, asset) = old.track;
                let (to, last) = (old.from + old.heard, old.start + old.heard);
                // Closed: its last checkpoint its end. Open: its last
                // checkpoint where it was when the run died.
                let ended = old.end_reason.map(|_| (to, last));
                transaction.execute(
                    "INSERT INTO observation_outbox (
                       observation_uuid, queue_entry_uuid, listener_uuid, played_on_server_uuid,
                       player_uuid,
                       track_uuid, audio_asset_uuid, copy_kind, source_item_uuid,
                       source_revision_number, started_at_ms, zone_name, started_mono_ms,
                       boot_uuid, start_reason, continues_observation_uuid, start_position_ms,
                       track_duration_ms, played_ms, heard_ranges_json, max_position_ms,
                       context_kind, shuffle, checkpoint_position_ms, checkpoint_at_ms,
                       checkpoint_mono_ms, end_position_ms, end_reason, ended_at_ms,
                       ended_mono_ms, next_attempt_at_ms, queued_at_ms)
                     VALUES (?1, NULL, ?2, ?3, ?3, ?4, ?5, 'master', ?6, 1, ?7, 'America/New_York',
                       ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, 'album', 0, ?16, ?17, NULL,
                       ?18, ?19, ?20, NULL, ?21, ?21)",
                    rusqlite::params![
                        old.listen.as_bytes(),
                        listener.as_bytes(),
                        server.as_bytes(),
                        appearance.as_bytes(),
                        asset.as_bytes(),
                        item.as_bytes(),
                        old.start,
                        old.mono,
                        old.boot.as_bytes(),
                        if old.continues.is_some() {
                            "resume"
                        } else {
                            "user_pick"
                        },
                        old.continues.map(|id| id.as_bytes().to_vec()),
                        old.from,
                        old.length,
                        old.heard,
                        format!("[[{},{to}]]", old.from),
                        to,
                        last,
                        ended.map(|(position, _)| position),
                        old.end_reason,
                        ended.map(|(_, at)| at),
                        ended.map(|_| last),
                    ],
                )?;
            }
            Ok(())
        })
        .unwrap();

    // The next run closes the open one as a crash, where and when its last
    // checkpoint was, with no clock reading to give.
    at.clock.set(T0 + 800_000);
    assert_eq!(close_crashed_listens(&servers).unwrap(), [crash]);
    let closed = outbox_listens(&servers, false)
        .unwrap()
        .into_iter()
        .find(|row| row.listen_id == Some(crash))
        .unwrap()
        .record
        .unwrap();
    let checkpoint_mono_ms: Option<i64> = servers
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT checkpoint_mono_ms FROM observation_outbox WHERE observation_uuid = ?1",
                [crash.as_bytes()],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(
        (
            &*closed.end_reason,
            closed.end_position_ms,
            closed.ended_at_ms,
            closed.ended_mono_ms
        ),
        ("crash", 155_000, T0 + 155_000, None)
    );
    assert_eq!((closed.played_ms, checkpoint_mono_ms), (155_000, None));
    assert_eq!(undelivered_listens(&servers).unwrap(), 3);

    let sent_at = T0 + 900_000;
    at.clock.set(sent_at);
    let stamps = SendStamps {
        sent_at_ms: sent_at,
        sent_mono_ms: 50 + (sent_at - (T0 + 240_000)),
        sent_boot: next_boot,
    };
    let history = at.library.history();
    let delivered = deliver_listens_to(
        &servers,
        &Destination {
            library: at.library.library_id(),
            ingest: &|record| match history.ingest_listen(record, stamps, None)? {
                Ingested::Stored(_) => Ok(DeliveryOutcome::Stored),
                Ingested::Duplicate => Ok(DeliveryOutcome::Duplicate),
                Ingested::Conflict => Ok(DeliveryOutcome::Conflict),
            },
        },
        &*at.clock,
        &|| Ok(()),
        MAX_BACKOFF_MS,
        &|| false,
    )
    .unwrap();
    assert_eq!(
        (delivered.delivered.len(), delivered.failed),
        (3, Vec::new())
    );
    assert_eq!(undelivered_listens(&servers).unwrap(), 0);

    // Stored as such a build's listens were: no end clock, nothing
    // approximate, and records that say neither.
    let stored: (i64, i64, i64) = at
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT (SELECT count(*) FROM history_observation WHERE kind = 'capture'),
                        (SELECT count(*) FROM history_observation
                         WHERE record LIKE '%endedMonoMs%'
                            OR record LIKE '%heardRangesApproximate%'),
                        (SELECT count(*) FROM play_event)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?)
        })
        .unwrap();
    assert_eq!(stored, (3, 0, 2));

    // The crash and its resume, in two boots with no end clock between
    // them, are one play, joined by their dates; the other is its own.
    let plays = at
        .library
        .history()
        .recent_plays(at.listener, 10, None)
        .unwrap();
    let shape: Vec<(Option<i64>, usize)> = plays
        .iter()
        .map(|play| (play.played_ms, play.listens.len()))
        .collect();
    assert_eq!(shape, [(Some(240_000), 1), (Some(300_000), 2)]);

    // And a rebuild derives exactly what ingest did.
    let incremental = derived_history(&at.library.history()).unwrap();
    at.library
        .history()
        .rebuild_history(
            WriteRequest {
                method: "history.rebuild",
                command: None,
                client: None,
            },
            false,
            |rebuilt| rebuilt.changed.to_string(),
        )
        .map(|changed| assert_eq!(changed, "0"))
        .unwrap();
    assert_eq!(derived_history(&at.library.history()).unwrap(), incremental);
}

#[test]
fn a_listen_begun_from_an_artists_page_that_lost_its_output_is_taken() {
    let at = library();
    let mut record = at.listen(1, 0, T0, 200_000);
    record.context_kind = "artist".to_owned();
    record.end_reason = "output_lost".to_owned();
    assert!(matches!(
        at.send(&record, PlayRule::CURRENT),
        Ingested::Stored(_)
    ));
}

/// A Last.fm account on the rig's library, and an import of one scrobble of
/// it.
fn scrobble_of(at: &Library, account: Id, at_s: i64, artist: &str, title: &str) {
    let mut key = b"echo".to_vec();
    key.extend_from_slice(&at_s.to_be_bytes());
    let batch = ritornel_source::Batch {
        records: vec![ritornel_source::ImportRecord {
            source_key: key,
            played_at_ms: at_s * 1000,
            track: ritornel_source::TrackText {
                artist: artist.to_owned(),
                album: Some("Tin Weather".to_owned()),
                title: title.to_owned(),
            },
            ids: ritornel_source::Identifiers::default(),
            payload_json: "{}".to_owned(),
        }],
        span: ritornel_source::Span {
            from_ms: at_s * 1000,
            to_ms: at_s * 1000 + 1000,
        },
        cursor: "{}".to_owned(),
    };
    at.library
        .history()
        .ingest(Observations::Imports {
            account,
            batch: &batch,
            full: false,
        })
        .unwrap();
}

#[test]
fn a_counted_listen_is_recorded_before_it_is_sent_once_and_its_echo_joins_its_play() {
    use crate::Settled;

    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start = T0 + 10 * MINUTE;
    // A 60% play counts; a 40% skip does not; a play from before scrobbling
    // was turned on is not sent.
    let counted = at.listen(1, 0, start, 144_000);
    let skipped = at.listen(2, 1, start + 5 * MINUTE, 120_000);
    let before = at.listen(3, 0, start - 5 * MINUTE, 200_000);
    for listen in [&counted, &skipped, &before] {
        at.send(listen, PlayRule::CURRENT);
    }
    let from = start - MINUTE;
    assert_eq!(
        at.library.history().plan_deliveries(account, from).unwrap(),
        1
    );
    let revision = at.library.meta().unwrap().revision;
    assert_eq!(
        at.library.history().plan_deliveries(account, from).unwrap(),
        0
    );
    assert_eq!(at.library.meta().unwrap().revision, revision);

    let due = at
        .library
        .history()
        .take_due_deliveries(account, 0, 50)
        .unwrap();
    assert_eq!(due.len(), 1);
    let sent = &due[0];
    assert_eq!(
        (
            sent.artist.as_str(),
            sent.title.as_str(),
            sent.album.as_deref()
        ),
        ("Moss Arcade", "Paper Kites", Some("Tin Weather"))
    );
    assert_eq!(sent.timestamp_s, start / 1000);
    assert_eq!(sent.duration_ms, Some(240_000));
    // The row says who sent it: this server, the hub.
    assert_eq!(
        at.count(
            "SELECT count(*) FROM history_delivery d JOIN library_meta m ON m.hub_server_id = d.sent_by_server_id"
        ),
        1
    );
    // Taken once, it is not taken again.
    assert!(
        at.library
            .history()
            .take_due_deliveries(account, 0, 50)
            .unwrap()
            .is_empty()
    );
    at.library
        .history()
        .settle_deliveries(vec![(
            sent.delivery,
            Settled::Accepted {
                artist: "Moss Arcade".to_owned(),
                title: "Paper Kites".to_owned(),
            },
        )])
        .unwrap();
    assert_eq!(
        at.library.history().delivery_counts(account).unwrap(),
        [("accepted".to_owned(), 1)]
    );

    // The echo comes back through the import, as Last.fm spells it.
    let plays_before = at.count("SELECT count(*) FROM play_event");
    scrobble_of(&at, account, start / 1000, "moss arcade", "Paper Kites");
    assert_eq!(at.count("SELECT count(*) FROM play_event"), plays_before);
    assert_eq!(
        at.count(
            "SELECT count(*) FROM play_event_observation WHERE role = 'corroborating'
             AND observation_id IN (
                 SELECT id FROM history_observation WHERE kind = 'scrobble_import'
             )"
        ),
        1
    );
    // A play with the account's own observation is never sent there again.
    assert_eq!(
        at.library.history().plan_deliveries(account, from).unwrap(),
        0
    );
    // A scrobble of the same second naming another track is not the echo.
    scrobble_of(&at, account, start / 1000 + 1, "Moss Arcade", "Lanternfish");
    assert_eq!(
        at.count("SELECT count(*) FROM play_event"),
        plays_before + 1
    );

    let incremental = derived_history(&at.library.history()).unwrap();
    at.rebuild(PlayRule::CURRENT, false);
    assert_eq!(derived_history(&at.library.history()).unwrap(), incremental);

    // A Spotify stream at the same moment is never joined to the echo of a
    // listen of this library's own: the two are two players. The other
    // scrobble is offered, and joins its stream.
    let streams = vec![
        crate::history_tests::import_store_tests::stream(start, 144_000, "Paper Kites"),
        crate::history_tests::import_store_tests::stream(start + 1000, 144_000, "Lanternfish"),
    ];
    let report = at
        .library
        .history()
        .stream_dry_run(streams.clone())
        .unwrap();
    assert_eq!((report.scrobbles, report.scrobbles_echoes), (1, 1));
    assert_eq!(report.tiers[0].joined, 1);

    // A second copy of the echo, as a read that shifted could store, stands
    // as a play of its own, and is still never offered to a stream.
    let again = ritornel_source::Batch {
        records: vec![ritornel_source::ImportRecord {
            source_key: b"again".to_vec(),
            played_at_ms: start,
            track: ritornel_source::TrackText {
                artist: "moss arcade".to_owned(),
                album: Some("Tin Weather".to_owned()),
                title: "Paper Kites".to_owned(),
            },
            ids: ritornel_source::Identifiers::default(),
            payload_json: "{}".to_owned(),
        }],
        span: ritornel_source::Span {
            from_ms: start,
            to_ms: start + 1000,
        },
        cursor: "{}".to_owned(),
    };
    at.library
        .history()
        .ingest(Observations::Imports {
            account,
            batch: &again,
            full: false,
        })
        .unwrap();
    let report = at.library.history().stream_dry_run(streams).unwrap();
    assert_eq!((report.scrobbles, report.scrobbles_echoes), (1, 2));
    assert_eq!(report.tiers[0].joined, 1);
}

#[test]
fn retry_put_off_while_clock_ran_ahead_is_due_once_it_is_back() {
    use crate::{LONGEST_RETRY_MS, Settled};

    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start = T0 + 10 * MINUTE;
    at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
    assert_eq!(at.library.history().plan_deliveries(account, 0).unwrap(), 1);
    let take = || {
        at.library
            .history()
            .take_due_deliveries(account, 0, 50)
            .unwrap()
    };
    let put_off = |due: &[crate::Due], now: i64| {
        at.library
            .history()
            .settle_deliveries(vec![(
                due[0].delivery,
                Settled::Later {
                    detail: "daily limit".to_owned(),
                    at_ms: now + LONGEST_RETRY_MS,
                },
            )])
            .unwrap();
    };
    // Put off for the longest wait, it waits.
    let now = start + 5 * MINUTE;
    at.clock.set(now);
    put_off(&take(), now);
    assert!(take().is_empty());
    // Put off by a clock three days ahead, it is due once the clock is back.
    let ahead = now + 3 * 24 * 60 * MINUTE;
    at.clock.set(ahead);
    put_off(&take(), ahead);
    at.clock.set(now + MINUTE);
    assert_eq!(take().len(), 1);
}

#[test]
fn a_delivery_a_run_left_sending_is_unknown_and_never_sent_again() {
    use crate::Settled;

    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start = T0 + 10 * MINUTE;
    at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
    at.send(
        &at.listen(2, 1, start + 5 * MINUTE, 300_000),
        PlayRule::CURRENT,
    );
    assert_eq!(at.library.history().plan_deliveries(account, 0).unwrap(), 2);
    let due = at
        .library
        .history()
        .take_due_deliveries(account, 0, 1)
        .unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(at.library.history().abandon_sending().unwrap(), 1);
    // The other is sent, refused for now, and due again later.
    let later = at
        .library
        .history()
        .take_due_deliveries(account, 0, 50)
        .unwrap();
    assert_eq!(later.len(), 1);
    at.library
        .history()
        .settle_deliveries(vec![(
            later[0].delivery,
            Settled::Later {
                detail: "offline".to_owned(),
                at_ms: start + 60 * MINUTE,
            },
        )])
        .unwrap();
    assert!(
        at.library
            .history()
            .take_due_deliveries(account, 0, 50)
            .unwrap()
            .is_empty()
    );
    at.clock.set(start + 61 * MINUTE);
    assert_eq!(
        at.library
            .history()
            .take_due_deliveries(account, 0, 50)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        at.library.history().delivery_counts(account).unwrap(),
        [("sending".to_owned(), 1), ("unknown".to_owned(), 1)]
    );
    // A play older than the service takes is not eligible.
    at.clock.set(start + crate::SEND_WITHIN_MS + 30 * MINUTE);
    at.send(
        &at.listen(3, 2, start + 30 * MINUTE, 25_000),
        PlayRule::CURRENT,
    );
    assert_eq!(at.library.history().plan_deliveries(account, 0).unwrap(), 0);
}

/// Excludes the play of the listen with this key, as the correction call
/// will, and derives again.
fn exclude_listen(at: &Library, key: Id) {
    let server = at.server.server_id;
    at.library
        .write(
            WriteRequest {
                method: "test.exclude",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::STATS),
            move |write| {
                let connection = write.connection();
                connection.execute(
                    "INSERT INTO history_observation
                       (public_uuid, endpoint_id, external_key, kind, listener_id, captured_at_ms,
                        received_at_ms, zone_basis, record_version, record, ingested_at_revision,
                        rev)
                     VALUES (randomblob(16),
                             (SELECT id FROM history_endpoint WHERE kind = 'manual'),
                             ?2, 'adjustment', 1, 0, 0, 'none', 1, '{\"type\":\"exclude\"}',
                             ?1, ?1)",
                    (write.rev(), key.as_bytes()),
                )?;
                let correction = connection.last_insert_rowid();
                connection.execute(
                    "INSERT INTO history_adjustment (observation_id, verb, rev)
                     VALUES (?1, 'exclude', ?2)",
                    (correction, write.rev()),
                )?;
                connection.execute(
                    "INSERT INTO history_adjustment_target
                       (adjustment_id, target_observation_id, rev)
                     SELECT ?1, o.id, ?3 FROM history_observation o
                     JOIN history_endpoint e ON e.id = o.endpoint_id
                     JOIN server s ON s.id = e.server_id
                     WHERE s.public_uuid = ?2 AND o.external_key = ?4",
                    (correction, server.as_bytes(), write.rev(), key.as_bytes()),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    at.rebuild(PlayRule::CURRENT, false);
}

#[test]
fn a_queued_play_that_is_no_longer_eligible_is_withdrawn_and_never_sent() {
    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start = T0 + 10 * MINUTE;
    let excluded = at.listen(1, 0, start, 200_000);
    let aged = at.listen(2, 1, start + 5 * MINUTE, 300_000);
    for listen in [&excluded, &aged] {
        at.send(listen, PlayRule::CURRENT);
    }
    assert_eq!(at.library.history().plan_deliveries(account, 0).unwrap(), 2);
    // Excluded after it was queued: it is not sent.
    exclude_listen(&at, excluded.observation_id.into());
    let due = at
        .library
        .history()
        .take_due_deliveries(account, 0, 50)
        .unwrap();
    assert_eq!(
        due.iter().map(|due| due.title.as_str()).collect::<Vec<_>>(),
        ["Lanternfish"]
    );
    assert_eq!(
        at.count("SELECT count(*) FROM history_delivery WHERE state = 'withdrawn'"),
        1
    );
    // Too old by the time it is due: not sent.
    at.library
        .history()
        .settle_deliveries(vec![(
            due[0].delivery,
            crate::Settled::Later {
                detail: "offline".to_owned(),
                at_ms: start + 30 * 24 * 60 * MINUTE,
            },
        )])
        .unwrap();
    at.clock.set(start + 30 * 24 * 60 * MINUTE);
    assert!(
        at.library
            .history()
            .take_due_deliveries(account, 0, 50)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        at.count("SELECT count(*) FROM history_delivery WHERE state = 'withdrawn'"),
        2
    );
    assert_eq!(
        at.count("SELECT count(*) FROM history_delivery WHERE state = 'sending'"),
        0
    );
}

#[test]
fn a_queued_play_from_before_scrobbling_was_turned_on_again_is_withdrawn() {
    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start = T0 + 10 * MINUTE;
    at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
    assert_eq!(at.library.history().plan_deliveries(account, 0).unwrap(), 1);
    // Scrobbling turned off and on again after the play: from then on.
    let cutoff = start + 20 * MINUTE;
    assert!(
        at.library
            .history()
            .take_due_deliveries(account, cutoff, 50)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        at.count("SELECT count(*) FROM history_delivery WHERE state = 'withdrawn'"),
        1
    );
}

#[test]
fn an_echo_imported_while_its_scrobble_was_sending_joins_its_play_once_the_answer_is_recorded() {
    use crate::Settled;

    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start = T0 + 10 * MINUTE;
    at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
    at.library.history().plan_deliveries(account, 0).unwrap();
    let [sent] = at
        .library
        .history()
        .take_due_deliveries(account, 0, 50)
        .unwrap()
        .try_into()
        .unwrap();
    // Last.fm takes it under a corrected title, and a sync running at the
    // same time brings that echo back before the answer is recorded.
    scrobble_of(
        &at,
        account,
        start / 1000,
        "Moss Arcade",
        "Paper Kites (Remastered)",
    );
    assert_eq!(at.count("SELECT count(*) FROM play_event"), 2);
    at.library
        .history()
        .settle_deliveries(vec![(
            sent.delivery,
            Settled::Accepted {
                artist: "Moss Arcade".to_owned(),
                title: "Paper Kites (Remastered)".to_owned(),
            },
        )])
        .unwrap();
    // The answer names the echo: it joins the play, and counts once.
    assert_eq!(at.count("SELECT count(*) FROM play_event"), 1);
    let incremental = derived_history(&at.library.history()).unwrap();
    at.rebuild(PlayRule::CURRENT, false);
    assert_eq!(derived_history(&at.library.history()).unwrap(), incremental);
}

#[test]
fn a_play_another_scrobbler_already_sent_to_the_account_is_not_sent_again() {
    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start = T0 + 10 * MINUTE;
    let first = at.listen(1, 0, start, 200_000);
    let second = at.listen(2, 1, start + 10 * MINUTE, 300_000);
    at.send(&first, PlayRule::CURRENT);
    // Another player scrobbled the first play itself, a second later.
    scrobble_of(&at, account, start / 1000 + 1, "moss arcade", "PAPER KITES");
    // Before it is queued: it is not.
    assert_eq!(at.library.history().plan_deliveries(account, 0).unwrap(), 0);
    // After it is queued: it is not sent.
    at.send(&second, PlayRule::CURRENT);
    assert_eq!(at.library.history().plan_deliveries(account, 0).unwrap(), 1);
    scrobble_of(
        &at,
        account,
        (start + 10 * MINUTE) / 1000,
        "Moss Arcade",
        "Lanternfish",
    );
    assert!(
        at.library
            .history()
            .take_due_deliveries(account, 0, 50)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        at.count(
            "SELECT count(*) FROM history_delivery WHERE state = 'withdrawn'
             AND detail LIKE '%already%'"
        ),
        2
    );
    // A play of another track in the same second is not that play.
    let third = at.listen(3, 2, start + 30 * MINUTE, 25_000);
    let fourth = at.listen(4, 0, start + 40 * MINUTE, 200_000);
    at.send(&third, PlayRule::CURRENT);
    at.send(&fourth, PlayRule::CURRENT);
    scrobble_of(
        &at,
        account,
        (start + 40 * MINUTE) / 1000,
        "Moss Arcade",
        "Salt Road",
    );
    assert_eq!(at.library.history().plan_deliveries(account, 0).unwrap(), 1);
}

#[test]
fn one_scrobble_another_player_sent_keeps_back_one_play_of_ours_and_no_more() {
    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    // Two plays of one track in one second, as from two players at once,
    // and the other player scrobbled one of them itself.
    let start = T0 + 10 * MINUTE;
    let first = at.listen(1, 0, start, 200_000);
    let second = at.listen(2, 0, start + 500, 200_000);
    at.send(&first, PlayRule::CURRENT);
    at.send(&second, PlayRule::CURRENT);
    scrobble_of(&at, account, start / 1000 + 1, "moss arcade", "PAPER KITES");
    let withdrawn = || {
        at.count(
            "SELECT count(*) FROM history_delivery WHERE state = 'withdrawn'
             AND detail LIKE '%already%'",
        )
    };
    // Before they are queued: one is kept back, the other is sent.
    assert_eq!(at.library.history().plan_deliveries(account, 0).unwrap(), 1);
    assert_eq!(withdrawn(), 1);
    assert_eq!(
        at.library
            .history()
            .take_due_deliveries(account, 0, 50)
            .unwrap()
            .len(),
        1
    );

    // After they are queued, the same: the scrobble is checked against
    // each as its turn comes, and it stands for one.
    let later = start + 20 * MINUTE;
    let third = at.listen(3, 1, later, 300_000);
    let fourth = at.listen(4, 1, later + 300, 300_000);
    at.send(&third, PlayRule::CURRENT);
    at.send(&fourth, PlayRule::CURRENT);
    assert_eq!(at.library.history().plan_deliveries(account, 0).unwrap(), 2);
    scrobble_of(&at, account, later / 1000, "Moss Arcade", "Lanternfish");
    let due = at
        .library
        .history()
        .take_due_deliveries(account, 0, 50)
        .unwrap();
    assert_eq!(due.len(), 1, "{due:?}");
    assert_eq!(withdrawn(), 2);

    // A second scrobble of that second stands for the other.
    let fifth = at.listen(5, 0, start + 40 * MINUTE, 200_000);
    let sixth = at.listen(6, 0, start + 40 * MINUTE + 200, 200_000);
    at.send(&fifth, PlayRule::CURRENT);
    at.send(&sixth, PlayRule::CURRENT);
    for at_s in [
        (start + 40 * MINUTE) / 1000,
        (start + 40 * MINUTE) / 1000 - 1,
    ] {
        scrobble_of(&at, account, at_s, "Moss Arcade", "Paper Kites");
    }
    assert_eq!(at.library.history().plan_deliveries(account, 0).unwrap(), 0);
    assert_eq!(withdrawn(), 4);
}

#[test]
fn scrobbles_another_player_sent_a_second_apart_each_keep_back_one_play_however_they_chain() {
    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    // Plays of one track at 0, 2 and 4 seconds, and the other player's
    // scrobbles at 1 and 3: two scrobbles keep back two plays, never three,
    // whichever is looked at last.
    let start = (T0 + 10 * MINUTE) / 1000 * 1000;
    for (key, after) in [(1, 0), (2, 2_000), (3, 4_000)] {
        at.send(
            &at.listen(key, 0, start + after, 200_000),
            PlayRule::CURRENT,
        );
    }
    for after_s in [1, 3] {
        scrobble_of(
            &at,
            account,
            start / 1000 + after_s,
            "Moss Arcade",
            "Paper Kites",
        );
    }
    assert_eq!(at.library.history().plan_deliveries(account, 0).unwrap(), 1);
    assert_eq!(
        at.count(
            "SELECT count(*) FROM history_delivery WHERE state = 'withdrawn'
             AND detail LIKE '%already%'"
        ),
        2
    );
}

#[test]
fn a_play_withdrawn_under_names_edited_since_it_was_queued_claims_its_scrobble_under_them() {
    use ritornel_domain::library::Kind;
    let at = library();
    seed_metadata_claims(&at);
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start = (T0 + 10 * MINUTE) / 1000 * 1000;
    at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
    assert_eq!(at.library.history().plan_deliveries(account, 0).unwrap(), 1);
    // Its title is edited before it is sent, and the other player's
    // scrobble names the track as it is now.
    at.library
        .set_metadata_edit(
            WriteRequest {
                method: "catalog.edit",
                command: None,
                client: None,
            },
            Kind::TrackAppearance,
            at.tracks[0].0,
            "title",
            "Paper Kites (Edited)",
        )
        .unwrap();
    scrobble_of(
        &at,
        account,
        start / 1000,
        "Moss Arcade",
        "Paper Kites (Edited)",
    );
    assert!(
        at.library
            .history()
            .take_due_deliveries(account, 0, 50)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        at.count(
            "SELECT count(*) FROM history_delivery WHERE state = 'withdrawn'
             AND title = 'Paper Kites (Edited)'"
        ),
        1,
        "withdrawn under the names it was checked by"
    );
    // So the one scrobble is claimed, and another play of it beside the
    // first is sent.
    at.send(&at.listen(2, 0, start + 1_000, 200_000), PlayRule::CURRENT);
    assert_eq!(at.library.history().plan_deliveries(account, 0).unwrap(), 1);
    assert_eq!(
        at.library
            .history()
            .take_due_deliveries(account, 0, 50)
            .unwrap()
            .len(),
        1
    );
}

/// What a program that knows nothing of Ritornel would do with an export:
/// read each line as JSON, and the table as CSV, with nothing of this
/// crate's but the folder's name.
mod reading_an_export {
    use serde_json::Value;

    pub(super) fn lines(path: &std::path::Path) -> Vec<Value> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// RFC 4180, as far as a quoted cell with a comma, a quote or a line
    /// break.
    pub(super) fn table(path: &std::path::Path) -> Vec<std::collections::HashMap<String, String>> {
        let text = std::fs::read_to_string(path).unwrap();
        let mut rows = Vec::new();
        let (mut row, mut cell, mut quoted, mut chars) =
            (Vec::new(), String::new(), false, text.chars().peekable());
        while let Some(c) = chars.next() {
            match (quoted, c) {
                (true, '"') if chars.peek() == Some(&'"') => {
                    chars.next();
                    cell.push('"');
                }
                (true, '"') => quoted = false,
                (true, c) => cell.push(c),
                (false, '"') => quoted = true,
                (false, ',') => row.push(std::mem::take(&mut cell)),
                (false, '\r') => {}
                (false, '\n') => {
                    row.push(std::mem::take(&mut cell));
                    rows.push(std::mem::take(&mut row));
                }
                (false, c) => cell.push(c),
            }
        }
        let mut rows = rows.into_iter();
        let header = rows.next().unwrap();
        rows.map(|row| header.iter().cloned().zip(row).collect())
            .collect()
    }
}

#[test]
fn an_export_gives_a_skipped_listen_with_what_it_was_played_from_an_imported_play_and_a_cleared_rating()
 {
    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let (release, release_title): ([u8; 16], String) = at
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT public_uuid, display_title FROM release ORDER BY id LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .unwrap();

    // A listen skipped twenty seconds into the second track, begun from
    // the album's page, and one that finished.
    let start = T0 + 10 * MINUTE;
    let mut skipped = at.listen(7, 1, start, 20_000);
    skipped.end_reason = "next".to_owned();
    skipped.context_id = crate::ContextId::named("album", Id::from_bytes(release));
    at.send(&skipped, PlayRule::CURRENT);
    let finished = at.listen(8, 0, start + 5 * MINUTE, ALBUM[0].length_ms);
    at.send(&finished, PlayRule::CURRENT);
    // One taken out of history again.
    exclude_listen(&at, Id::from_bytes([8; 16]));
    // A scrobble from years before, imported.
    scrobble_of(
        &at,
        account,
        1_500_000_000,
        "Ada Example, \"Quoted\"",
        "Tin Roof",
    );
    // Four stars, then none.
    let recording: [u8; 16] = at
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT rec.public_uuid FROM source_item si
                 JOIN recording rec ON rec.id = si.current_recording_id
                 WHERE si.public_uuid = ?1",
                [at.tracks[0].1.as_bytes()],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    for (key, value) in [(0x51, Some(80)), (0x52, None)] {
        at.library
            .history()
            .set_rating(
                WriteRequest {
                    method: "library.setRating",
                    command: Some(crate::Command {
                        id: Id::from_bytes([key; 16]),
                        fingerprint: crate::Fingerprint::of("library.setRating", &[key]),
                    }),
                    client: None,
                },
                Id::from_bytes(recording),
                value,
                |_, _| String::new(),
            )
            .unwrap();
    }

    // Where the listener said they were, and a recording rated and then
    // merged into another.
    let second: [u8; 16] = at
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT rec.public_uuid FROM source_item si
                 JOIN recording rec ON rec.id = si.current_recording_id
                 WHERE si.public_uuid = ?1",
                [at.tracks[1].1.as_bytes()],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    at.library
        .write(
            WriteRequest {
                method: "test.zone_and_merge",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let connection = write.connection();
                connection.execute(
                    "UPDATE listener
                     SET zone_periods_json =
                       '[{\"zoneName\":\"Europe/London\",\"fromMs\":1483228800000,\
                         \"toMs\":1704067200000}]',
                         zones_rev = ?1, rev = ?1
                     WHERE id = 1",
                    [write.rev()],
                )?;
                connection.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     SELECT a.id, 'recording', b.id, ?3
                     FROM recording a, recording b
                     WHERE a.public_uuid = ?1 AND b.public_uuid = ?2",
                    (recording.as_slice(), second.as_slice(), write.rev()),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let scratch = crate::testing::Scratch::new();
    let exported = at
        .library
        .history()
        .export_record(scratch.path(), T0 + 99 * MINUTE)
        .unwrap();
    assert_eq!(
        (exported.observations, exported.ratings),
        (4, 2),
        "two captures, an import and an adjustment"
    );

    // From here on, only what is in the folder.
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(scratch.path().join("manifest.json")).unwrap())
            .unwrap();
    assert_eq!(
        (&manifest["format"], &manifest["version"]),
        (
            &serde_json::json!("ritornel-record"),
            &serde_json::json!(crate::EXPORT_VERSION)
        )
    );
    assert_eq!(
        manifest["zonePeriods"],
        serde_json::json!([{
            "listenerId": ritornel_contract::ListenerId::from(at.listener).to_string(),
            "zoneName": "Europe/London",
            "fromAtMs": 1_483_228_800_000_i64,
            "toAtMs": 1_704_067_200_000_i64,
        }])
    );
    assert_eq!(
        manifest["files"]["plays.csv"]["playRuleVersions"],
        serde_json::json!([PlayRule::CURRENT.version])
    );
    let observations = reading_an_export::lines(&scratch.path().join("observations.jsonl"));
    let endpoint_kind = |id: &serde_json::Value| {
        manifest["endpoints"]
            .as_array()
            .unwrap()
            .iter()
            .find(|endpoint| endpoint["endpointId"] == *id)
            .unwrap()["kind"]
            .clone()
    };

    // The skipped capture, with what it was played from.
    let listen = observations
        .iter()
        .find(|line| line["kind"] == "capture" && line["capture"]["endReason"] == "next")
        .unwrap();
    assert_eq!(endpoint_kind(&listen["endpointId"]), "player");
    // The server it played on is named.
    assert!(
        manifest["servers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|server| server["serverId"] == listen["capture"]["playedOnServerId"]),
        "{manifest}"
    );
    assert_eq!(listen["capture"]["playedMs"], 20_000);
    assert_eq!(listen["capture"]["playedFrom"]["contextKind"], "album");
    assert_eq!(
        listen["capture"]["playedFrom"]["contextId"],
        ritornel_contract::ReleaseId::from(Id::from_bytes(release)).to_string()
    );
    assert_eq!(
        listen["capture"]["playedFrom"]["title"],
        release_title.as_str()
    );
    assert_eq!(listen["externalKey"], "07".repeat(16));
    assert_eq!(listen["record"]["endReason"], "next");
    // What its time is worked out from, beside the record.
    assert_eq!(
        listen["sentBootId"],
        ritornel_contract::BootId::from(BOOT).to_string()
    );
    assert!(listen["sentMonoMs"].is_i64(), "{listen}");

    // The imported play, as the service gave it.
    let import = observations
        .iter()
        .find(|line| line["kind"] == "scrobble_import")
        .unwrap();
    assert_eq!(endpoint_kind(&import["endpointId"]), "service");
    assert_eq!(
        import["scrobbleImport"]["artist"],
        "Ada Example, \"Quoted\""
    );
    assert_eq!(import["scrobbleImport"]["title"], "Tin Roof");
    assert_eq!(
        import["scrobbleImport"]["playedAtMs"],
        1_500_000_000_000_i64
    );
    assert_eq!(import["item"]["subject"]["title"], "Tin Roof");

    // The adjustment names what it excludes by endpoint and external key.
    let correction = observations
        .iter()
        .find(|line| line["kind"] == "adjustment")
        .unwrap();
    assert_eq!(correction["adjustment"]["verb"], "exclude");
    assert_eq!(
        correction["adjustment"]["targets"][0]["externalKey"],
        "08".repeat(16)
    );

    // The rating, then its clearing.
    let ratings = reading_an_export::lines(&scratch.path().join("ratings.jsonl"));
    let of_it: Vec<_> = ratings
        .iter()
        .filter(|line| {
            line["recording"]["recordingId"]
                == ritornel_contract::RecordingId::from(Id::from_bytes(recording)).to_string()
        })
        .collect();
    assert_eq!(of_it.len(), 2);
    // Said of the recording since merged away, and what that is now.
    for line in &of_it {
        assert_eq!(
            line["now"]["recordingId"],
            ritornel_contract::RecordingId::from(Id::from_bytes(second)).to_string()
        );
    }
    assert_eq!(
        (&of_it[0]["value"], &of_it[0]["cleared"]),
        (&80.into(), &false.into())
    );
    assert_eq!(
        (of_it[1].get("value"), &of_it[1]["cleared"]),
        (None, &true.into())
    );

    // The plays as a table: the import's, the skip's and the excluded one.
    let plays = reading_an_export::table(&scratch.path().join("plays.csv"));
    assert_eq!(plays.len() as u64, exported.plays);
    let imported = plays
        .iter()
        .find(|play| play["source"] == "service")
        .unwrap();
    assert_eq!(imported["artist"], "Ada Example, \"Quoted\"");
    assert_eq!(imported["played_at_ms"], "1500000000000");
    let skip = plays
        .iter()
        .find(|play| play["external_key"] == "07".repeat(16))
        .unwrap();
    assert_eq!(
        (
            skip["outcome"].as_str(),
            skip["counts"].as_str(),
            skip["played_from"].as_str()
        ),
        ("skipped", "0", "album")
    );
    let excluded = plays
        .iter()
        .find(|play| play["external_key"] == "08".repeat(16))
        .unwrap();
    assert_eq!(excluded["excluded"], "1");

    // Each kind of line, whole: camelCase, prefixed IDs, numeric instants,
    // and nothing said as `null`.
    let manifest_golden = serde_json::json!({
        "endpoints": [
            {
                "endpointId": "endpoint_01a1e10280807869aa6b6c6d6e6f7071",
                "kind": "player",
                "name": "player",
                "playerId": "player_01a1e10280807021a223242526272829",
                "serverId": "server_01a1e10280807021a223242526272829",
            },
            {
                "endpointId": "endpoint_01a1e10280807273b475767778797a7b",
                "kind": "manual",
                "name": "corrections",
            },
            {
                "endpointId": "endpoint_01a1e10280807495969798999a9b9c9d",
                "kind": "service",
                "name": "lastfm:someone",
            },
        ],
        "exportedAtMs": 1_794_782_340_000_i64,
        "files": {
            "deliveries.jsonl": { "lines": 0 },
            "observations.jsonl": { "lines": 4 },
            "plays.csv": {
                "grouperVersions": [7],
                "playRuleVersions": [2],
                "rows": 3,
            },
            "ratings.jsonl": { "lines": 2 },
            "run_streams.jsonl": { "lines": 0 },
            "runs.jsonl": { "lines": 0 },
        },
        "format": "ritornel-record",
        "libraryId": "01a1e102-8080-7455-9657-58595a5b5c5d",
        "listeners": [
            {
                "listenerId": "listener_01a1e10280807e5fa061626364656667",
                "name": "owner",
            },
        ],
        "servers": [
            {
                "name": "desk",
                "serverId": "server_01a1e10280807021a223242526272829",
            },
        ],
        "sources": [
            {
                "kind": "folder",
                "name": "music",
                "sourceId": "source_01a1e1028080768788898a8b8c8d8e8f",
            },
            {
                "kind": "lastfm",
                "name": "someone",
                "sourceId": "source_01a1e10280807e9fa0a1a2a3a4a5a6a7",
            },
        ],
        "version": 6,
        "zonePeriods": [
            {
                "fromAtMs": 1_483_228_800_000_i64,
                "listenerId": "listener_01a1e10280807e5fa061626364656667",
                "toAtMs": 1_704_067_200_000_i64,
                "zoneName": "Europe/London",
            },
        ],
    });
    let capture_golden = serde_json::json!({
        "capture": {
            "copyKind": "master",
            "endPositionMs": 20000,
            "endReason": "next",
            "endedAtMs": 1_794_777_020_000_i64,
            "heardRanges": [[0, 20000]],
            "heardRangesApproximate": false,
            "maxPositionMs": 20000,
            "pauseCount": 0,
            "playedFrom": {
                "contextId": "release_01a1e10280807a9b9c9d9e9fa0a1a2a3",
                "contextKind": "album",
                "title": "Tin Weather",
            },
            "playedMs": 20000,
            "playedOnServerId": "server_01a1e10280807021a223242526272829",
            "queued": { "album": "Tin Weather", "title": "Lanternfish" },
            "seekCount": 0,
            "shuffle": false,
            "startPositionMs": 0,
            "startReason": "user_pick",
            "startedAtMs": 1_794_777_000_000_i64,
            "trackDurationMs": 300_000,
        },
        "capturedAtMs": 1_794_777_020_000_i64,
        "clockSkewMs": 0,
        "endpointId": "endpoint_01a1e10280807869aa6b6c6d6e6f7071",
        "externalKey": "07070707070707070707070707070707",
        "item": {
            "itemKind": "file",
            "providerKey": "Moss Arcade/Tin Weather/02.flac",
            "sourceId": "source_01a1e1028080768788898a8b8c8d8e8f",
            "sourceItemId": "sourceitem_01a1e102808078098a0b0c0d0e0f1011",
        },
        "kind": "capture",
        "listenerId": "listener_01a1e10280807e5fa061626364656667",
        "localDate": "2026-11-15",
        "localHour": 16,
        "now": {
            "artist": "Moss Arcade",
            "recordingId": "recording_01a1e102808070e1a2e3e4e5e6e7e8e9",
            "title": "Lanternfish",
        },
        "receivedAtMs": 1_794_777_080_000_i64,
        "record": {
            "audioAssetId": "audioasset_01a1e102808074f5b6f7f8f9fafbfcfd",
            "bootId": "boot_b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0",
            "contextId": "release_01a1e10280807a9b9c9d9e9fa0a1a2a3",
            "contextKind": "album",
            "copyKind": "master",
            "endPositionMs": 20000,
            "endReason": "next",
            "endedAtMs": 1_794_777_020_000_i64,
            "endedMonoMs": 1_620_000,
            "heardRanges": [[0, 20000]],
            "listenerId": "listener_01a1e10280807e5fa061626364656667",
            "maxPositionMs": 20000,
            "observationId": "observation_07070707070707070707070707070707",
            "pauseCount": 0,
            "playedMs": 20000,
            "playedOnServerId": "server_01a1e10280807021a223242526272829",
            "recordVersion": 1,
            "seekCount": 0,
            "shuffle": false,
            "sourceItemId": "sourceitem_01a1e102808078098a0b0c0d0e0f1011",
            "sourceRevisionNumber": 1,
            "startPositionMs": 0,
            "startReason": "user_pick",
            "startedAtMs": 1_794_777_000_000_i64,
            "startedMonoMs": 1_600_000,
            "trackDurationMs": 300_000,
            "trackId": "track_01a1e10280807aebacedeeeff0f1f2f3",
            "zoneName": "America/New_York",
        },
        "recordVersion": 1,
        "sentAtMs": 1_794_777_080_000_i64,
        "sentBootId": "boot_b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0",
        "sentMonoMs": 1_680_000,
        "utcOffsetMinutes": -300,
        "zoneBasis": "captured",
        "zoneName": "America/New_York",
    });
    let adjustment_golden = serde_json::json!({
        "adjustment": {
            "targets": [
                {
                    "endpointId": "endpoint_01a1e10280807869aa6b6c6d6e6f7071",
                    "externalKey": "08080808080808080808080808080808",
                },
            ],
            "verb": "exclude",
        },
        "capturedAtMs": 0,
        "endpointId": "endpoint_01a1e10280807273b475767778797a7b",
        "externalKey": "08080808080808080808080808080808",
        "kind": "adjustment",
        "listenerId": "listener_01a1e10280807e5fa061626364656667",
        "receivedAtMs": 0,
        "record": { "type": "exclude" },
        "recordVersion": 1,
        "zoneBasis": "none",
    });
    let scrobble_golden = serde_json::json!({
        "capturedAtMs": 1_794_777_600_000_i64,
        "endpointId": "endpoint_01a1e10280807495969798999a9b9c9d",
        "externalKey": "6563686f0000000059682f00",
        "item": {
            "itemKind": "scrobble_subject",
            "providerKey": "[\"Ada Example, \\\"Quoted\\\"\",\"Tin Weather\",\"Tin Roof\"]",
            "sourceId": "source_01a1e10280807e9fa0a1a2a3a4a5a6a7",
            "sourceItemId": "sourceitem_01a1e114d00072b3b4b5b6b7b8b9babb",
            "subject": {
                "album": "Tin Weather",
                "artist": "Ada Example, \"Quoted\"",
                "title": "Tin Roof",
            },
        },
        "kind": "scrobble_import",
        "listenerId": "listener_01a1e10280807e5fa061626364656667",
        "receivedAtMs": 1_794_777_600_000_i64,
        "record": {},
        "recordVersion": 1,
        "scrobbleImport": {
            "album": "Tin Weather",
            "artist": "Ada Example, \"Quoted\"",
            "playedAtMs": 1_500_000_000_000_i64,
            "title": "Tin Roof",
        },
        "zoneBasis": "none",
    });
    let rating_golden = serde_json::json!({
        "actorKind": "person",
        "cleared": true,
        "kind": "rating",
        "listenerId": "listener_01a1e10280807e5fa061626364656667",
        "now": {
            "artist": "Moss Arcade",
            "recordingId": "recording_01a1e102808070e1a2e3e4e5e6e7e8e9",
            "title": "Lanternfish",
        },
        "ratedAtMs": 1_794_777_600_000_i64,
        "recording": {
            "artist": "Moss Arcade",
            "recordingId": "recording_01a1e102808074a5a6a7a8a9aaabacad",
            "title": "Paper Kites",
        },
    });
    assert_eq!(manifest, manifest_golden);
    assert_eq!(*listen, capture_golden);
    assert_eq!(*correction, adjustment_golden);
    assert_eq!(*import, scrobble_golden);
    assert_eq!(*of_it[1], rating_golden);
    let csv = std::fs::read_to_string(scratch.path().join("plays.csv")).unwrap();
    let mut rows = csv.lines();
    assert_eq!(
        rows.next(),
        Some(concat!(
            "play_id,listener_id,played_at_ms,local_date,zone_name,artist,title,album,",
            "played_ms,duration_ms,outcome,counts,excluded,played_from,source,",
            "endpoint_id,external_key,corroborated_by"
        ))
    );
    assert!(
        rows.any(|row| row
            == concat!(
                "play_1c7850ec3a906f3c29976d9781369537,",
                "listener_01a1e10280807e5fa061626364656667,1794777000000,2026-11-15,",
                "America/New_York,Moss Arcade,Lanternfish,Tin Weather,20000,300000,",
                "skipped,0,0,album,player,endpoint_01a1e10280807869aa6b6c6d6e6f7071,",
                "07070707070707070707070707070707,"
            )),
        "{csv}"
    );

    // A play that has lost its primary observation is still a row of the
    // table, with no source.
    at.library
        .write(
            WriteRequest {
                method: "test.orphan",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::STATS),
            |write| {
                write.connection().execute(
                    "DELETE FROM play_event_observation WHERE role = 'primary'",
                    [],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    let again = crate::testing::Scratch::new();
    let exported_again = at
        .library
        .history()
        .export_record(again.path(), T0)
        .unwrap();
    assert_eq!(exported_again.plays, exported.plays);
    let plays = reading_an_export::table(&again.path().join("plays.csv"));
    assert!(plays.iter().all(|play| play["source"].is_empty()));
}

#[test]
fn scrobbles_that_ended_unknown_or_withdrawn_are_counted_from_when_they_ended_until_set_aside() {
    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start = T0 + 10 * MINUTE;
    let sent = at.listen(1, 0, start, 200_000);
    let excluded = at.listen(2, 1, start + 5 * MINUTE, 300_000);
    for listen in [&sent, &excluded] {
        at.send(listen, PlayRule::CURRENT);
    }
    assert_eq!(
        at.library
            .history()
            .lost_scrobbles(i64::MIN, Some("someone"), true)
            .unwrap(),
        crate::LostScrobbles::default()
    );
    assert_eq!(at.library.history().plan_deliveries(account, 0).unwrap(), 2);
    // One is being sent when the run ends; the other is excluded first.
    at.clock.set(start + 20 * MINUTE);
    let due = at
        .library
        .history()
        .take_due_deliveries(account, 0, 1)
        .unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(at.library.history().abandon_sending().unwrap(), 1);
    let after_unknown = at.library.meta().unwrap().revision;
    at.clock.set(start + 30 * MINUTE);
    exclude_listen(&at, excluded.observation_id.into());
    assert!(
        at.library
            .history()
            .take_due_deliveries(account, 0, 50)
            .unwrap()
            .is_empty()
    );

    let lost = at
        .library
        .history()
        .lost_scrobbles(i64::MIN, Some("someone"), true)
        .unwrap();
    let unknown = lost.unknown.unwrap();
    assert_eq!((unknown.count, unknown.since_ms), (1, start + 20 * MINUTE));
    assert_eq!(
        unknown.detail.as_deref(),
        Some("the server stopped while it was being sent")
    );
    let withdrawn = lost.withdrawn.unwrap();
    assert_eq!(withdrawn.count, 1);
    assert_eq!(withdrawn.detail.as_deref(), Some("its play is excluded"));

    // The first's echo comes back with the next import: it arrived after
    // all, and is not lost.
    scrobble_of(
        &at,
        account,
        due[0].timestamp_s,
        &due[0].artist,
        &due[0].title,
    );
    let echoed = at
        .library
        .history()
        .lost_scrobbles(i64::MIN, Some("someone"), true)
        .unwrap();
    assert_eq!(echoed.unknown, None);
    assert_eq!(echoed.withdrawn.unwrap().count, 1);

    // Set aside by the revision after the first: only the second is
    // left, whatever the clock says.
    at.clock.set(T0);
    let lost = at
        .library
        .history()
        .lost_scrobbles(after_unknown, Some("someone"), true)
        .unwrap();
    assert_eq!(lost.withdrawn.unwrap().count, 1);
    // And by the revision now, nothing.
    assert_eq!(
        at.library
            .history()
            .lost_scrobbles(at.library.meta().unwrap().revision, Some("someone"), true)
            .unwrap(),
        crate::LostScrobbles::default()
    );
}

#[test]
fn scrobbles_refused_with_their_request_count_until_the_account_takes_one_again() {
    use crate::Settled;

    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start = T0 + 10 * MINUTE;
    at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
    at.send(
        &at.listen(2, 1, start + 5 * MINUTE, 300_000),
        PlayRule::CURRENT,
    );
    assert_eq!(at.library.history().plan_deliveries(account, 0).unwrap(), 2);
    // The key is refused: the request and the play in it.
    let first = at
        .library
        .history()
        .take_due_deliveries(account, 0, 1)
        .unwrap();
    at.library
        .history()
        .settle_deliveries(vec![(
            first[0].delivery,
            Settled::Refused("Invalid API key".to_owned()),
        )])
        .unwrap();
    let refused = at
        .library
        .history()
        .lost_scrobbles(i64::MIN, Some("someone"), true)
        .unwrap()
        .refused
        .unwrap();
    assert_eq!(
        (refused.count, refused.detail.as_deref()),
        (1, Some("Invalid API key"))
    );
    // Dismissed: set aside.
    assert_eq!(
        at.library
            .history()
            .lost_scrobbles(at.library.meta().unwrap().revision, Some("someone"), true)
            .unwrap()
            .refused,
        None
    );
    // Not the signed-in account's, or none signed in: nothing to put right.
    for signed_in in [Some("someone else"), None] {
        assert_eq!(
            at.library
                .history()
                .lost_scrobbles(i64::MIN, signed_in, true)
                .unwrap()
                .refused,
            None
        );
    }
    // Put right: the next is taken, and the refusal is over.
    let second = at
        .library
        .history()
        .take_due_deliveries(account, 0, 1)
        .unwrap();
    at.library
        .history()
        .settle_deliveries(vec![(
            second[0].delivery,
            Settled::Accepted {
                artist: second[0].artist.clone(),
                title: second[0].title.clone(),
            },
        )])
        .unwrap();
    assert_eq!(
        at.library
            .history()
            .lost_scrobbles(i64::MIN, Some("someone"), true)
            .unwrap()
            .refused,
        None
    );
}

fn recording_of_track(at: &Library, index: usize) -> Id {
    let item = at.tracks[index].1;
    at.library
        .read(move |connection| {
            Ok(connection.query_row(
                "SELECT r.public_uuid FROM source_item si
                 JOIN recording r ON r.id = si.current_recording_id
                 WHERE si.public_uuid = ?1",
                [item.as_bytes()],
                |row| Ok(Id::from_bytes(row.get(0)?)),
            )?)
        })
        .unwrap()
}

fn import_keys_oldest_first(at: &Library, endpoint: Id) -> Vec<Vec<u8>> {
    at.library
        .read(move |connection| {
            let mut stmt = connection.prepare(
                "SELECT o.external_key FROM history_observation o
                 JOIN history_endpoint e ON e.id = o.endpoint_id
                 WHERE e.public_uuid = ?1 AND o.kind = 'scrobble_import'
                 ORDER BY o.played_at_ms, o.id",
            )?;
            let rows = stmt.query_map([endpoint.as_bytes()], |row| row.get::<_, Vec<u8>>(0))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap()
}

#[test]
fn of_two_plays_sharing_one_scrobbled_text_one_moves_to_another_recording_and_survives_rebuild() {
    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let endpoint = at.library.account_endpoint(account).unwrap();
    let rec_a = recording_of_track(&at, 0);
    let rec_b = recording_of_track(&at, 1);
    let rec_c = recording_of_track(&at, 2);
    let app_b = at.tracks[1].0;

    // Two imported plays share one scrobbled text, matching track 0 (rec_a).
    scrobble_of(&at, account, 1_500_000_000, "Moss Arcade", ALBUM[0].title);
    scrobble_of(&at, account, 1_500_003_600, "Moss Arcade", ALBUM[0].title);
    let keys = import_keys_oldest_first(&at, endpoint);
    assert_eq!(keys.len(), 2);

    let before = at
        .library
        .history()
        .recent_plays(at.listener, 10, None)
        .unwrap();
    assert_eq!(before.len(), 2);
    assert!(before.iter().all(|play| play.recording == Some(rec_a)));
    assert_eq!(at.rebuild(PlayRule::CURRENT, true).changed, 0);

    // Move ONLY the first observation to rec_b (with app_b).
    let (_, corr_id) = at
        .library
        .history()
        .set_observation_recording(
            WriteRequest {
                method: "history.setRecording",
                command: None,
                client: None,
            },
            CorrectionTargets::Observations(vec![(endpoint, keys[0].clone())]),
            Some(rec_b),
            Some(app_b),
            Some("live cut".to_owned()),
        )
        .unwrap();

    // Incremental derive moved the older play and left the newer one on rec_a.
    let after = at
        .library
        .history()
        .recent_plays(at.listener, 10, None)
        .unwrap();
    assert_eq!(
        after
            .iter()
            .map(|play| (play.recording, play.appearance))
            .collect::<Vec<_>>(),
        [
            (Some(rec_a), Some(at.tracks[0].0)),
            (Some(rec_b), Some(app_b))
        ]
    );

    // history rebuild --dry-run agrees with incremental derive, and a full
    // rebuild keeps the first play on rec_b.
    assert_eq!(at.rebuild(PlayRule::CURRENT, true).changed, 0);
    assert_eq!(at.rebuild(PlayRule::CURRENT, false).changed, 0);

    // Running rebind (as after a rescan) leaves the overridden play alone.
    at.library
        .write(
            WriteRequest {
                method: "test.rebind",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            |write| {
                rebind(write)?;
                Ok(String::new())
            },
        )
        .unwrap();
    assert_eq!(at.rebuild(PlayRule::CURRENT, true).changed, 0);

    // Merging rec_b into rec_c moves the corrected play through the redirect
    // while keeping rec_b stored on its history_adjustment, so undoing the merge
    // returns it to rec_b.
    at.library
        .write(
            WriteRequest {
                method: "test.merge",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let conn = write.connection();
                conn.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     SELECT a.id, 'recording', b.id, ?3
                     FROM recording a, recording b
                     WHERE a.public_uuid = ?1 AND b.public_uuid = ?2",
                    (rec_b.as_bytes(), rec_c.as_bytes(), write.rev()),
                )?;
                rebind(write)?;
                Ok(String::new())
            },
        )
        .unwrap();
    let merged = at
        .library
        .history()
        .recent_plays(at.listener, 10, None)
        .unwrap();
    assert_eq!(merged[1].recording, Some(rec_c));
    assert_eq!(at.rebuild(PlayRule::CURRENT, true).changed, 0);

    // Export records the set_recording correction with its named recording and
    // current canonical recording.
    let scratch = crate::testing::Scratch::new();
    at.library
        .history()
        .export_record(scratch.path(), T0 + 10 * MINUTE)
        .unwrap();
    let exported_obs = reading_an_export::lines(&scratch.path().join("observations.jsonl"));
    let exported_corr = exported_obs
        .iter()
        .find(|line| line["kind"] == "adjustment")
        .unwrap();
    assert_eq!(exported_corr["adjustment"]["verb"], "set_recording");
    assert_eq!(
        exported_corr["adjustment"]["setRecording"]["recordingId"],
        ritornel_contract::RecordingId::from(rec_b).to_string()
    );
    assert_eq!(
        exported_corr["adjustment"]["setRecording"]["now"]["recordingId"],
        ritornel_contract::RecordingId::from(rec_c).to_string()
    );

    // Undo the merge: play returns to rec_b.
    at.library
        .write(
            WriteRequest {
                method: "test.unmerge",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let conn = write.connection();
                conn.execute(
                    "DELETE FROM entity_successor
                     WHERE kind = 'recording'
                       AND entity_id = (SELECT id FROM recording WHERE public_uuid = ?1)",
                    [rec_b.as_bytes()],
                )?;
                rebind(write)?;
                Ok(String::new())
            },
        )
        .unwrap();
    let unmerged = at
        .library
        .history()
        .recent_plays(at.listener, 10, None)
        .unwrap();
    assert_eq!(unmerged[1].recording, Some(rec_b));
    assert_eq!(at.rebuild(PlayRule::CURRENT, true).changed, 0);

    // Revoking the correction returns the first play to rec_a immediately and
    // after a rebuild.
    at.library
        .history()
        .revoke_correction(
            WriteRequest {
                method: "history.revoke",
                command: None,
                client: None,
            },
            corr_id,
            Some("actually studio".to_owned()),
        )
        .unwrap();
    let revoked = at
        .library
        .history()
        .recent_plays(at.listener, 10, None)
        .unwrap();
    assert!(revoked.iter().all(|play| play.recording == Some(rec_a)));
    assert_eq!(at.rebuild(PlayRule::CURRENT, true).changed, 0);
}

#[test]
fn a_recording_correction_by_date_range_or_to_unbound_survives_rebuild() {
    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let endpoint = at.library.account_endpoint(account).unwrap();
    let rec_a = recording_of_track(&at, 0);
    let rec_b = recording_of_track(&at, 1);
    let rec_c = recording_of_track(&at, 2);

    // Three plays of track 0 at t=1000s, t=2000s, t=3000s, plus one play of
    // track 1 inside the middle window at t=2500s.
    scrobble_of(&at, account, 1_500_001_000, "Moss Arcade", ALBUM[0].title);
    scrobble_of(&at, account, 1_500_002_000, "Moss Arcade", ALBUM[0].title);
    scrobble_of(&at, account, 1_500_002_500, "Moss Arcade", ALBUM[1].title);
    scrobble_of(&at, account, 1_500_003_000, "Moss Arcade", ALBUM[0].title);

    let subject_a: Id = at
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT public_uuid FROM source_item
                 WHERE item_kind = 'scrobble_subject' AND provider_key LIKE '%\"' || ?1 || '\"%'",
                [ALBUM[0].title],
                |row| Ok(Id::from_bytes(row.get(0)?)),
            )?)
        })
        .unwrap();

    // Move plays of subject_a in [1_500_001_500_000, 1_500_002_800_000) to rec_c.
    at.library
        .history()
        .set_observation_recording(
            WriteRequest {
                method: "history.setRecording",
                command: None,
                client: None,
            },
            CorrectionTargets::Window {
                endpoint,
                from_ms: Some(1_500_001_500_000),
                to_ms: Some(1_500_002_800_000),
                source_item: Some(subject_a),
            },
            Some(rec_c),
            None,
            None,
        )
        .unwrap();
    let out = crate::testing::Scratch::new();
    at.library.history().export_record(out.path(), T0).unwrap();
    let jsonl = std::fs::read_to_string(out.path().join("observations.jsonl")).unwrap();
    let correction = jsonl
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|row| row["kind"] == "adjustment")
        .unwrap();
    assert_eq!(
        correction["adjustment"]["setRecording"]["sourceItemId"],
        ritornel_contract::SourceItemId::from(subject_a).to_string()
    );
    assert_eq!(
        correction["adjustment"]["window"],
        serde_json::json!({
            "endpointId": ritornel_contract::EndpointId::from(endpoint).to_string(),
            "fromAtMs": 1_500_001_500_000_i64,
            "toAtMs": 1_500_002_800_000_i64,
        })
    );

    // Unbind the newest play (at t=3000s) explicitly.
    let keys = import_keys_oldest_first(&at, endpoint);
    at.library
        .history()
        .set_observation_recording(
            WriteRequest {
                method: "history.setRecording",
                command: None,
                client: None,
            },
            CorrectionTargets::Observations(vec![(endpoint, keys[3].clone())]),
            None,
            None,
            Some("not owned".to_owned()),
        )
        .unwrap();

    let plays = at
        .library
        .history()
        .recent_plays(at.listener, 10, None)
        .unwrap();
    // Newest first: t=3000 (unbound), t=2500 (track 1 untouched: rec_b),
    // t=2000 (window override: rec_c), t=1000 (track 0 untouched: rec_a).
    assert_eq!(
        plays.iter().map(|play| play.recording).collect::<Vec<_>>(),
        [None, Some(rec_b), Some(rec_c), Some(rec_a)]
    );
    assert_eq!(at.rebuild(PlayRule::CURRENT, true).changed, 0);
    assert_eq!(at.rebuild(PlayRule::CURRENT, false).changed, 0);
}

#[test]
fn invalid_recording_correction_inputs_are_refused() {
    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let endpoint = at.library.account_endpoint(account).unwrap();
    scrobble_of(&at, account, 1_500_000_000, "Moss Arcade", ALBUM[0].title);
    let keys = import_keys_oldest_first(&at, endpoint);
    let rec_a = recording_of_track(&at, 0);
    let app_b = at.tracks[1].0;
    let req = || WriteRequest {
        method: "history.setRecording",
        command: None,
        client: None,
    };

    // Empty observation list.
    assert!(matches!(
        at.library.history().set_observation_recording(
            req(),
            CorrectionTargets::Observations(Vec::new()),
            Some(rec_a),
            None,
            None,
        ),
        Err(Error::Invalid(_))
    ));
    // Appearance without recording.
    assert!(matches!(
        at.library.history().set_observation_recording(
            req(),
            CorrectionTargets::Observations(vec![(endpoint, keys[0].clone())]),
            None,
            Some(app_b),
            None,
        ),
        Err(Error::Invalid(_))
    ));
    // Appearance belonging to another recording.
    assert!(matches!(
        at.library.history().set_observation_recording(
            req(),
            CorrectionTargets::Observations(vec![(endpoint, keys[0].clone())]),
            Some(rec_a),
            Some(app_b),
            None,
        ),
        Err(Error::Invalid(_))
    ));
    // Window ending before it begins.
    assert!(matches!(
        at.library.history().set_observation_recording(
            req(),
            CorrectionTargets::Window {
                endpoint,
                from_ms: Some(2000),
                to_ms: Some(1000),
                source_item: None,
            },
            Some(rec_a),
            None,
            None,
        ),
        Err(Error::Invalid(_))
    ));
    // Out-of-range window timestamps that cannot be exported as ISO-8601.
    assert!(matches!(
        at.library.history().set_observation_recording(
            req(),
            CorrectionTargets::Window {
                endpoint,
                from_ms: Some(i64::MAX),
                to_ms: None,
                source_item: None,
            },
            Some(rec_a),
            None,
            None,
        ),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        at.library.history().set_observation_recording(
            req(),
            CorrectionTargets::Window {
                endpoint,
                from_ms: None,
                to_ms: Some(i64::MIN),
                source_item: None,
            },
            Some(rec_a),
            None,
            None,
        ),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn recording_only_correction_on_a_listen_shows_and_exports_the_new_recording() {
    let at = library();
    let listen = at.listen(0x31, 0, T0 - 5 * MINUTE, 180_000);
    at.send(&listen, PlayRule::CURRENT);

    // Find the listen's observation endpoint and key.
    let (endpoint, source_key): (Id, Vec<u8>) = at
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT e.public_uuid, o.external_key FROM history_observation o
                 JOIN history_endpoint e ON e.id = o.endpoint_id
                 WHERE o.kind = 'capture'",
                [],
                |row| Ok((Id::from_bytes(row.get(0)?), row.get(1)?)),
            )?)
        })
        .unwrap();

    let rec_b = recording_of_track(&at, 1);
    at.library
        .history()
        .set_observation_recording(
            WriteRequest {
                method: "history.setRecording",
                command: None,
                client: None,
            },
            CorrectionTargets::Observations(vec![(endpoint, source_key)]),
            Some(rec_b),
            None,
            None,
        )
        .unwrap();

    let plays = at
        .library
        .history()
        .recent_plays(at.listener, 10, None)
        .unwrap();
    assert_eq!(plays.len(), 1);
    assert_eq!(plays[0].recording, Some(rec_b));
    assert_eq!(plays[0].title.as_deref(), Some(ALBUM[1].title));
    assert_eq!(plays[0].album, None);

    let out = crate::testing::Scratch::new();
    at.library.history().export_record(out.path(), T0).unwrap();
    let csv = std::fs::read_to_string(out.path().join("plays.csv")).unwrap();
    assert!(csv.contains(ALBUM[1].title), "plays.csv was:\n{csv}");
    assert!(!csv.contains(ALBUM[0].title), "plays.csv was:\n{csv}");
}

#[test]
fn recording_correction_accepts_merged_recording_appearance_and_exports_now_appearance() {
    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let endpoint = at.library.account_endpoint(account).unwrap();
    scrobble_of(&at, account, 1_500_000_000, "Moss Arcade", ALBUM[0].title);
    let keys = import_keys_oldest_first(&at, endpoint);

    // Redirect recording 1 into recording 2; track 1's appearance still has
    // recording_id = rec_1 while its recording's canonical_id is rec_2.
    let rec_1 = recording_of_track(&at, 1);
    let rec_2 = recording_of_track(&at, 2);
    let app_1 = at.tracks[1].0;
    let app_2 = at.tracks[2].0;
    at.library
        .write(
            WriteRequest {
                method: "test.merge",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                write.connection().execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     SELECT a.id, 'recording', b.id, ?3
                     FROM recording a, recording b
                     WHERE a.public_uuid = ?1 AND b.public_uuid = ?2",
                    (
                        rec_1.as_bytes().as_slice(),
                        rec_2.as_bytes().as_slice(),
                        write.rev(),
                    ),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    // Naming canonical rec_2 with app_1 (whose row belongs to merged rec_1)
    // succeeds, and exporting includes now.appearance.
    at.library
        .history()
        .set_observation_recording(
            WriteRequest {
                method: "history.setRecording",
                command: None,
                client: None,
            },
            CorrectionTargets::Observations(vec![(endpoint, keys[0].clone())]),
            Some(rec_2),
            Some(app_1),
            None,
        )
        .unwrap();

    let plays = at
        .library
        .history()
        .recent_plays(at.listener, 10, None)
        .unwrap();
    assert_eq!(plays[0].recording, Some(rec_2));

    // Also redirect app_1 -> app_2 and check export's now.appearance follows it.
    at.library
        .write(
            WriteRequest {
                method: "test.mergeApp",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                write.connection().execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     SELECT a.id, 'track', b.id, ?3
                     FROM track a, track b
                     WHERE a.public_uuid = ?1 AND b.public_uuid = ?2",
                    (
                        app_1.as_bytes().as_slice(),
                        app_2.as_bytes().as_slice(),
                        write.rev(),
                    ),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let out = crate::testing::Scratch::new();
    at.library.history().export_record(out.path(), T0).unwrap();
    let jsonl = std::fs::read_to_string(out.path().join("observations.jsonl")).unwrap();
    let corr_line = jsonl
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|row| row["kind"] == "adjustment")
        .unwrap();
    assert_eq!(
        corr_line,
        serde_json::json!({
            "adjustment": {
                "setRecording": {
                    "now": {
                        "recordingId": "recording_01a1e10280807c1d9e1f202122232425",
                        "trackId": "track_01a1e10280807627a8292a2b2c2d2e2f",
                    },
                    "recordingId": "recording_01a1e102808070e1a2e3e4e5e6e7e8e9",
                    "trackId": "track_01a1e10280807aebacedeeeff0f1f2f3",
                },
                "targets": [
                    {
                        "endpointId": "endpoint_01a1e10280807495969798999a9b9c9d",
                        "externalKey": "6563686f0000000059682f00",
                    },
                ],
                "verb": "set_recording",
            },
            "capturedAtMs": 1_794_776_400_000_i64,
            "endpointId": "endpoint_01a1e10280807273b475767778797a7b",
            "externalKey": "01a1e10280807cbdbebfc0c1c2c3c4c5",
            "kind": "adjustment",
            "listenerId": "listener_01a1e10280807e5fa061626364656667",
            "receivedAtMs": 1_794_776_400_000_i64,
            "record": {
                "recordingId": "recording_01a1e10280807c1d9e1f202122232425",
                "trackId": "track_01a1e10280807aebacedeeeff0f1f2f3",
                "type": "set_recording",
            },
            "recordVersion": 1,
            "zoneBasis": "none",
        })
    );
    assert_eq!(
        corr_line["adjustment"]["setRecording"]["now"]["recordingId"],
        ritornel_contract::RecordingId::from(rec_2).to_string()
    );
    assert_eq!(
        corr_line["adjustment"]["setRecording"]["now"]["trackId"],
        ritornel_contract::TrackId::from(app_2).to_string()
    );
}

#[test]
fn pending_delivery_is_withdrawn_when_its_listen_is_corrected_or_unbound() {
    use crate::Settled;
    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start = T0 - 5 * MINUTE;
    let listen1 = at.listen(0x41, 0, start, 180_000);
    let listen2 = at.listen(0x42, 0, start + 10_000, 180_000);
    let listen3 = at.listen(0x43, 0, start + 20_000, 180_000);
    at.send(&listen1, PlayRule::CURRENT);
    at.send(&listen2, PlayRule::CURRENT);
    at.send(&listen3, PlayRule::CURRENT);
    let queued = at
        .library
        .history()
        .plan_deliveries(account, start - MINUTE)
        .unwrap();
    assert_eq!(queued, 3);

    // Put listen3 through one transient attempt (attempts == 1, back to pending).
    let attempt = at
        .library
        .history()
        .take_due_deliveries(account, start - MINUTE, 3)
        .unwrap();
    assert_eq!(attempt.len(), 3);
    at.library
        .history()
        .settle_deliveries(vec![(
            attempt[2].delivery,
            Settled::Later {
                detail: "temporary error".to_owned(),
                at_ms: at.clock.now_ms(),
            },
        )])
        .unwrap();
    // Reset listen1 and listen2 back to never-attempted pending for this check.
    let (d0, d1) = (attempt[0].delivery, attempt[1].delivery);
    at.library
        .write(
            WriteRequest {
                method: "test.reset",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                write.connection().execute(
                    "UPDATE history_delivery
                     SET state = 'pending', attempts = 0, sent_by_server_id = NULL
                     WHERE id IN (?1, ?2)",
                    (d0, d1),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let listen_obs: Vec<(Id, Vec<u8>)> = at
        .library
        .read(|connection| {
            let mut stmt = connection.prepare(
                "SELECT e.public_uuid, o.external_key FROM history_observation o
                 JOIN history_endpoint e ON e.id = o.endpoint_id
                 WHERE o.kind = 'capture'
                 ORDER BY o.id",
            )?;
            let rows = stmt.query_map([], |row| Ok((Id::from_bytes(row.get(0)?), row.get(1)?)))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap();

    // Unbind listen1, and move both listen2 (never attempted) and listen3
    // (already attempted once) to track 1's recording.
    let rec_b = recording_of_track(&at, 1);
    at.library
        .history()
        .set_observation_recording(
            WriteRequest {
                method: "history.setRecording",
                command: None,
                client: None,
            },
            CorrectionTargets::Observations(vec![listen_obs[0].clone()]),
            None,
            None,
            None,
        )
        .unwrap();
    for target in [&listen_obs[1], &listen_obs[2]] {
        at.library
            .history()
            .set_observation_recording(
                WriteRequest {
                    method: "history.setRecording",
                    command: None,
                    client: None,
                },
                CorrectionTargets::Observations(vec![target.clone()]),
                Some(rec_b),
                None,
                None,
            )
            .unwrap();
    }

    // Unbound listen1 and already-attempted listen3 are withdrawn; never-attempted
    // listen2 refreshes to track 1's names and is taken to send.
    let due = at
        .library
        .history()
        .take_due_deliveries(account, start - MINUTE, 10)
        .unwrap();
    assert_eq!(due.len(), 1, "{due:?}");
    assert_eq!(due[0].delivery, attempt[1].delivery);
    assert_eq!(due[0].title, ALBUM[1].title);
    assert_eq!(due[0].artist, "Moss Arcade");
    let states: Vec<String> = at
        .library
        .read(|connection| {
            let mut stmt = connection.prepare("SELECT state FROM history_delivery ORDER BY id")?;
            let rows = stmt.query_map([], |row| row.get(0))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap();
    assert_eq!(states, ["withdrawn", "sending", "withdrawn"]);
    // Withdrawn listen3 is never re-planned.
    assert_eq!(
        at.library
            .history()
            .plan_deliveries(account, start - MINUTE)
            .unwrap(),
        0
    );
}

#[test]
fn moving_an_echo_between_two_listens_keeps_both_plays_after_incremental_rederive() {
    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    // Two listens starting in the same second, for track 0 (listen A, earlier
    // observation_id, and listen B, later observation_id).
    let start_s = (T0 - 5 * MINUTE) / 1000;
    let start_ms = start_s * 1000;
    let listen_a = at.listen(0x51, 0, start_ms, 180_000);
    let listen_b = at.listen(0x52, 0, start_ms + 200, 180_000);
    at.send(&listen_a, PlayRule::CURRENT);
    at.send(&listen_b, PlayRule::CURRENT);

    let (obs_a, obs_b): (i64, i64) = at
        .library
        .read(|connection| {
            let a: i64 = connection.query_row(
                "SELECT id FROM history_observation WHERE kind = 'capture' AND played_at_ms = ?1",
                [start_ms],
                |row| row.get(0),
            )?;
            let b: i64 = connection.query_row(
                "SELECT id FROM history_observation WHERE kind = 'capture' AND played_at_ms = ?1",
                [start_ms + 200],
                |row| row.get(0),
            )?;
            Ok((a, b))
        })
        .unwrap();
    let endpoint_row: i64 = at
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT endpoint_id FROM service_account WHERE public_uuid = ?1",
                [account.as_bytes().as_slice()],
                |row| row.get(0),
            )?)
        })
        .unwrap();

    // First, an accepted delivery on listen B matches the imported scrobble so
    // the import corroborates listen B's play.
    at.library
        .write(
            WriteRequest {
                method: "test.acceptedB",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                write.connection().execute(
                    "INSERT INTO history_delivery
                       (observation_id, endpoint_id, state, sent_at_s, artist, title,
                        accepted_artist, accepted_title, created_at_ms, updated_at_ms, rev)
                     VALUES (?1, ?2, 'accepted', ?3, 'Moss Arcade', ?4, 'Moss Arcade', ?4, ?5, ?5, ?6)",
                    rusqlite::params![
                        obs_b,
                        endpoint_row,
                        start_s,
                        ALBUM[0].title,
                        write.now_ms(),
                        write.rev(),
                    ],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    scrobble_of(&at, account, start_s, "Moss Arcade", ALBUM[0].title);
    assert_eq!(
        at.library
            .history()
            .recent_plays(at.listener, 10, None)
            .unwrap()
            .len(),
        2
    );

    // Now an accepted delivery for listen A (earlier observation_id) settles at
    // the same second, moving the echo's preferred owner from listen B to A.
    at.library
        .write(
            WriteRequest {
                method: "test.acceptedA",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                write.connection().execute(
                    "INSERT INTO history_delivery
                       (observation_id, endpoint_id, state, sent_at_s, artist, title,
                        accepted_artist, accepted_title, created_at_ms, updated_at_ms, rev)
                     VALUES (?1, ?2, 'accepted', ?3, 'Moss Arcade', ?4, 'Moss Arcade', ?4, ?5, ?5, ?6)",
                    rusqlite::params![
                        obs_a,
                        endpoint_row,
                        start_s,
                        ALBUM[0].title,
                        write.now_ms(),
                        write.rev(),
                    ],
                )?;
                let delivery_id = write.connection().last_insert_rowid();
                rederive_delivery(write, delivery_id)?;
                Ok(String::new())
            },
        )
        .unwrap();

    // Both listens must still have plays, matching a full rebuild.
    assert_eq!(
        at.library
            .history()
            .recent_plays(at.listener, 10, None)
            .unwrap()
            .len(),
        2
    );
    assert_eq!(at.rebuild(PlayRule::CURRENT, true).changed, 0);
}

#[test]
fn rebuild_leaves_play_continued_after_its_snapshot_to_its_last_write() {
    // Under the rule in force, the play is as the rebuild found it; under
    // another, the rebuild changes it once.
    let other = PlayRule {
        version: PlayRule::CURRENT.version + 1,
        ..PlayRule::CURRENT
    };
    for (rule, changed) in [(PlayRule::CURRENT, 0), (other, 1)] {
        let at = library();
        let (previous, resumed) = continued_listens(&at, T0 + 10 * MINUTE, false);
        at.send(&previous, PlayRule::CURRENT);
        let play = "SELECT hex(public_uuid) || '/' || play_rule_version || '/'
                           || (SELECT count(*) FROM play_event_observation)
                    FROM play_event";
        let text = |at: &Library| -> String {
            at.library
                .read(move |connection| Ok(connection.query_row(play, [], |row| row.get(0))?))
                .unwrap()
        };
        let id = text(&at).split('/').next().unwrap().to_owned();
        let revision = at.library.meta().unwrap().revision;
        // The resumed half arrives after the rebuild's snapshot, before its
        // batches.
        let rebuilt = rebuild_history_between(
            &at.library.history(),
            WriteRequest {
                method: "history.rebuild",
                command: None,
                client: None,
            },
            rule,
            |rebuilt| rebuilt.changed.to_string(),
            |_, attempt| {
                if attempt == 1 {
                    at.send(&resumed, PlayRule::CURRENT);
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(rebuilt, changed.to_string(), "{rule:?}");
        assert_eq!(text(&at), format!("{id}/{}/2", rule.version));
        // The mark, the listen and the last write: no batch wrote.
        assert_eq!(at.library.meta().unwrap().revision, revision + 3);
        assert_eq!(at.rebuild(rule, true).changed, 0);
    }
}

#[test]
fn rebuild_counts_play_forked_after_its_snapshot_in_its_last_write() {
    // A listen arriving after the snapshot takes the continuation from the
    // one the rebuild saw join, which then stands as a play of its own,
    // holding nothing stored since.
    let other = PlayRule {
        version: PlayRule::CURRENT.version + 1,
        ..PlayRule::CURRENT
    };
    for (rule, changed) in [(PlayRule::CURRENT, 0), (other, 2)] {
        let at = library();
        let start = T0 + 10 * MINUTE;
        let (previous, resumed) = continued_listens(&at, start, false);
        let mut earlier = at.listen(5, 1, start + 3 * MINUTE, 200_000);
        earlier.start_reason = "resume".to_owned();
        earlier.continues_observation_id = Some(previous.observation_id);
        earlier.start_position_ms = 155_000;
        at.send(&previous, PlayRule::CURRENT);
        at.send(&resumed, PlayRule::CURRENT);
        assert_eq!(at.count("SELECT count(*) FROM play_event"), 1);
        let revision = at.library.meta().unwrap().revision;
        let rebuilt = rebuild_history_between(
            &at.library.history(),
            WriteRequest {
                method: "history.rebuild",
                command: None,
                client: None,
            },
            rule,
            |rebuilt| rebuilt.changed.to_string(),
            |_, attempt| {
                if attempt == 1 {
                    at.send(&earlier, PlayRule::CURRENT);
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(rebuilt, changed.to_string(), "{rule:?}");
        let plays = "SELECT group_concat(play, ' ') FROM (
                       SELECT (SELECT group_concat(observation_id, '+') FROM (
                                 SELECT observation_id FROM play_event_observation
                                 WHERE play_event_id = pe.id ORDER BY observation_id))
                              || '/' || pe.play_rule_version AS play
                       FROM play_event pe ORDER BY play)";
        let found: String = at
            .library
            .read(move |connection| Ok(connection.query_row(plays, [], |row| row.get(0))?))
            .unwrap();
        assert_eq!(found, format!("1+3/{0} 2/{0}", rule.version), "{rule:?}");
        // The mark, the listen and the last write: no batch wrote.
        assert_eq!(at.library.meta().unwrap().revision, revision + 3);
        assert_eq!(at.rebuild(rule, true).changed, 0);
    }
}

/// Both a local recovery and a move can deliver the second half first.
fn continued_listens(at: &Library, start: i64, moved: bool) -> (ListenRecord, ListenRecord) {
    let mut previous = at.listen(3, 1, start, 155_000);
    previous.end_reason = if moved { "stopped" } else { "crash" }.to_owned();
    let mut resumed = at.listen(4, 1, start + 4 * MINUTE, 200_000);
    if moved {
        resumed.played_on_server_id = Id::from_bytes([0xab; 16]).into();
        at.library
            .register_server(resumed.played_on_server_id.into(), "Room", None)
            .unwrap();
    }
    resumed.start_reason = "resume".to_owned();
    resumed.continues_observation_id = Some(previous.observation_id);
    resumed.start_position_ms = 155_000;
    (previous, resumed)
}

#[test]
fn a_predecessor_arriving_late_does_not_schedule_its_play_again() {
    for moved in [false, true] {
        use crate::Settled;
        let at = library();
        let account = at
            .library
            .history()
            .ensure_service_account("lastfm", "someone", None)
            .unwrap();
        let start = T0 + 10 * MINUTE;
        let (previous, resumed) = continued_listens(&at, start, moved);
        // The resumed listen arrives first, counts and is sent.
        at.send(&resumed, PlayRule::CURRENT);
        assert_eq!(
            at.library
                .history()
                .plan_deliveries(account, start - MINUTE)
                .unwrap(),
            1
        );
        for due in at
            .library
            .history()
            .take_due_deliveries(account, 0, 50)
            .unwrap()
        {
            at.library
                .history()
                .settle_deliveries(vec![(
                    due.delivery,
                    Settled::Accepted {
                        artist: due.artist.clone(),
                        title: due.title.clone(),
                    },
                )])
                .unwrap();
        }
        // Its predecessor arrives and leads the play from then on: the play was
        // sent, and is not sent again.
        at.send(&previous, PlayRule::CURRENT);
        assert_eq!(at.count("SELECT count(*) FROM play_event"), 1);
        assert_eq!(at.rebuild(PlayRule::CURRENT, true).changed, 0);
        assert_eq!(
            at.library
                .history()
                .plan_deliveries(account, start - MINUTE)
                .unwrap(),
            0
        );
    }
}

#[test]
fn a_play_waiting_to_be_sent_when_its_predecessor_arrives_is_sent_once_from_it() {
    for moved in [false, true] {
        let at = library();
        let account = at
            .library
            .history()
            .ensure_service_account("lastfm", "someone", None)
            .unwrap();
        let start = T0 + 10 * MINUTE;
        let (previous, resumed) = continued_listens(&at, start, moved);
        at.send(&resumed, PlayRule::CURRENT);
        assert_eq!(
            at.library
                .history()
                .plan_deliveries(account, start - MINUTE)
                .unwrap(),
            1
        );
        // Not yet sent when the predecessor arrives: the waiting one is
        // withdrawn at its turn, and the play goes once, at its true start.
        at.send(&previous, PlayRule::CURRENT);
        assert_eq!(at.count("SELECT count(*) FROM play_event"), 1);
        assert_eq!(at.rebuild(PlayRule::CURRENT, true).changed, 0);
        assert_eq!(
            at.library
                .history()
                .plan_deliveries(account, start - MINUTE)
                .unwrap(),
            1
        );
        let due = at
            .library
            .history()
            .take_due_deliveries(account, 0, 50)
            .unwrap();
        assert_eq!(
            due.iter().map(|d| d.timestamp_s).collect::<Vec<_>>(),
            [start / 1000]
        );
        assert_eq!(
            at.count("SELECT count(*) FROM history_delivery WHERE state = 'withdrawn'"),
            1
        );
    }
}

#[test]
fn an_echo_of_one_play_does_not_withdraw_another_play_of_the_same_track() {
    use crate::Settled;
    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start = (T0 + 10 * MINUTE) / 1000 * 1000;
    // Two plays of one track a second apart, as two players could make.
    let first = at.listen(1, 0, start, 200_000);
    let second = at.listen(2, 0, start + 1_000, 200_000);
    at.send(&first, PlayRule::CURRENT);
    at.send(&second, PlayRule::CURRENT);
    assert_eq!(
        at.count("SELECT count(*) FROM play_event WHERE counts = 1"),
        2
    );
    assert_eq!(
        at.library
            .history()
            .plan_deliveries(account, start - MINUTE)
            .unwrap(),
        2
    );
    // The first is sent and its echo comes back.
    let due = at
        .library
        .history()
        .take_due_deliveries(account, 0, 1)
        .unwrap();
    assert_eq!(due[0].timestamp_s, start / 1000);
    at.library
        .history()
        .settle_deliveries(vec![(
            due[0].delivery,
            Settled::Accepted {
                artist: due[0].artist.clone(),
                title: due[0].title.clone(),
            },
        )])
        .unwrap();
    scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kites");
    // The echo is the first play's: the second is still sent.
    let due = at
        .library
        .history()
        .take_due_deliveries(account, 0, 50)
        .unwrap();
    assert_eq!(
        due.iter().map(|d| d.timestamp_s).collect::<Vec<_>>(),
        [start / 1000 + 1]
    );
}

#[test]
fn after_a_restore_the_import_finds_the_plays_the_service_took_and_only_those() {
    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start = (T0 + 10 * MINUTE) / 1000 * 1000;
    // Two plays of one track a second apart, and one of another track, all
    // waiting to be sent when the backup was taken.
    at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
    at.send(&at.listen(2, 0, start + 1_000, 200_000), PlayRule::CURRENT);
    at.send(
        &at.listen(3, 1, start + 10 * MINUTE, 250_000),
        PlayRule::CURRENT,
    );
    assert_eq!(
        at.library
            .history()
            .plan_deliveries(account, start - MINUTE)
            .unwrap(),
        3
    );
    at.library
        .write(
            WriteRequest {
                method: "test.restore",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                ritornel_history::hold_sending(write.connection(), start)?;
                Ok(String::new())
            },
        )
        .unwrap();
    // The server the backup was taken from sent the first before it went;
    // the import brings it back.
    scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kites");
    let counted = || at.count("SELECT count(*) FROM play_event WHERE counts = 1");
    assert_eq!(
        counted(),
        4,
        "until it is recognised, the echo is a play of its own"
    );
    assert!(
        at.library
            .history()
            .release_hold(account, FULL_READ)
            .unwrap()
    );
    // It is the first play's echo now, and the first is not sent again.
    assert_eq!(counted(), 3);
    assert_eq!(
        at.library.history().delivery_counts(account).unwrap(),
        [("accepted".to_owned(), 1), ("pending".to_owned(), 2)]
    );
    // The two the service did not take are sent, the near twin included.
    let mut sent = Vec::new();
    for _ in 0..2 {
        sent.extend(
            at.library
                .history()
                .take_due_deliveries(account, 0, 50)
                .unwrap()
                .into_iter()
                .map(|due| due.timestamp_s),
        );
    }
    assert_eq!(sent, [start / 1000 + 1, (start + 10 * MINUTE) / 1000]);
    let incremental = derived_history(&at.library.history()).unwrap();
    at.rebuild(PlayRule::CURRENT, false);
    assert_eq!(derived_history(&at.library.history()).unwrap(), incremental);
}

#[test]
fn after_a_restore_a_play_whose_names_the_service_corrected_is_not_sent_again() {
    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start = (T0 + 10 * MINUTE) / 1000 * 1000;
    // Three plays waiting to be sent when the backup was taken.
    at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
    at.send(
        &at.listen(2, 1, start + 10 * MINUTE, 250_000),
        PlayRule::CURRENT,
    );
    at.send(
        &at.listen(3, 0, start + 20 * MINUTE, 200_000),
        PlayRule::CURRENT,
    );
    assert_eq!(
        at.library
            .history()
            .plan_deliveries(account, start - MINUTE)
            .unwrap(),
        3
    );
    at.library
        .write(
            WriteRequest {
                method: "test.restore",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                ritornel_history::hold_sending(write.connection(), start)?;
                Ok(String::new())
            },
        )
        .unwrap();
    // The server the backup was taken from sent the first, and Last.fm
    // corrected its title as it took it.
    scrobble_keyed(
        &at,
        account,
        b"first",
        start / 1000,
        "Moss Arcade",
        "Paper Kite",
    );
    // Another player scrobbled another track in the second play's second.
    scrobble_keyed(
        &at,
        account,
        b"other",
        (start + 10 * MINUTE) / 1000,
        "Someone Else",
        "Elsewhere",
    );
    // The third's second holds two near scrobbles: neither can be told to
    // be its own.
    for (key, title) in [(&b"third-a"[..], "Paper Kite"), (b"third-b", "Paper Kits")] {
        scrobble_keyed(
            &at,
            account,
            key,
            (start + 20 * MINUTE) / 1000,
            "Moss Arcade",
            title,
        );
    }
    assert!(
        at.library
            .history()
            .release_hold(account, FULL_READ)
            .unwrap()
    );
    // The first is its echo's, and is not sent again; the others are sent.
    assert_eq!(
        at.library.history().delivery_counts(account).unwrap(),
        [("accepted".to_owned(), 1), ("pending".to_owned(), 2)]
    );
    let sent: Vec<i64> = at
        .library
        .history()
        .take_due_deliveries(account, 0, 50)
        .unwrap()
        .into_iter()
        .map(|due| due.timestamp_s)
        .collect();
    assert_eq!(
        sent,
        [(start + 10 * MINUTE) / 1000, (start + 20 * MINUTE) / 1000]
    );
    let played = |key: &[u8]| {
        at.library
            .read({
                let key = key.to_vec();
                move |connection| {
                    Ok(connection.query_row(
                        "SELECT count(*) FROM play_event_observation x
                         JOIN history_observation o ON o.id = x.observation_id
                         JOIN play_event_observation y ON y.play_event_id = x.play_event_id
                         JOIN history_observation l ON l.id = y.observation_id
                         WHERE o.external_key = ?1 AND l.kind = 'capture'",
                        [key],
                        |row| row.get::<_, i64>(0),
                    )?)
                }
            })
            .unwrap()
    };
    assert_eq!(played(b"first"), 1, "the echo joins its play");

    // A listen that reaches the hub after the import, as from a satellite,
    // whose scrobble Last.fm took with its artist corrected, is its echo's
    // too, and is never sent.
    let late = start + 5 * MINUTE;
    scrobble_keyed(
        &at,
        account,
        b"late",
        late / 1000,
        "Moss Arcades",
        "Lanternfish",
    );
    at.send(&at.listen(4, 1, late, 250_000), PlayRule::CURRENT);
    assert_eq!(played(b"late"), 1, "the late listen joins its echo");
    assert_eq!(at.library.history().plan_deliveries(account, 0).unwrap(), 0);
    let incremental = derived_history(&at.library.history()).unwrap();
    at.rebuild(PlayRule::CURRENT, false);
    assert_eq!(derived_history(&at.library.history()).unwrap(), incremental);
}

#[test]
fn a_play_joined_by_a_late_middle_listen_is_not_sent_again_from_its_first() {
    use crate::Settled;
    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start = T0 + 10 * MINUTE;
    // One hearing in three parts, each after a crash, the first and the
    // last long enough to count alone: the last arrives first and is sent,
    // then the first, and the middle one last.
    let mut first = at.listen(3, 1, start, 160_000);
    first.end_reason = "crash".to_owned();
    let mut middle = at.listen(4, 1, start + 4 * MINUTE, 20_000);
    middle.end_reason = "crash".to_owned();
    middle.continues_observation_id = Some(first.observation_id);
    middle.start_position_ms = 160_000;
    let mut last = at.listen(5, 1, start + 6 * MINUTE, 160_000);
    last.continues_observation_id = Some(middle.observation_id);
    last.start_position_ms = 140_000;
    at.send(&last, PlayRule::CURRENT);
    assert_eq!(
        at.library
            .history()
            .plan_deliveries(account, start - MINUTE)
            .unwrap(),
        1
    );
    for due in at
        .library
        .history()
        .take_due_deliveries(account, 0, 50)
        .unwrap()
    {
        at.library
            .history()
            .settle_deliveries(vec![(
                due.delivery,
                Settled::Accepted {
                    artist: due.artist.clone(),
                    title: due.title.clone(),
                },
            )])
            .unwrap();
    }
    at.send(&first, PlayRule::CURRENT);
    // Not yet one play with the last: the first part is planned alone.
    assert_eq!(
        at.library
            .history()
            .plan_deliveries(account, start - MINUTE)
            .unwrap(),
        1
    );
    at.send(&middle, PlayRule::CURRENT);
    // Whatever was planned for the first part before the three were one
    // play is not sent: the play went from its last part.
    let due = at
        .library
        .history()
        .take_due_deliveries(account, 0, 50)
        .unwrap();
    assert!(due.is_empty(), "{due:?}");
}

#[test]
fn a_full_read_never_sets_aside_an_echo_that_joined_a_listens_play() {
    use crate::Settled;
    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start = (T0 + 10 * MINUTE) / 1000 * 1000;
    at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
    at.library
        .history()
        .plan_deliveries(account, start - MINUTE)
        .unwrap();
    let due = at
        .library
        .history()
        .take_due_deliveries(account, 0, 50)
        .unwrap();
    at.library
        .history()
        .settle_deliveries(vec![(
            due[0].delivery,
            Settled::Accepted {
                artist: "Moss Arcade".to_owned(),
                title: "Paper Kites".to_owned(),
            },
        )])
        .unwrap();
    // The echo joins the listen's play. A full read that holds the same
    // scrobble under another key finds the echo gone, with a record of the
    // same track and time held: it is still not set aside, as the play it
    // is in is the listen's.
    scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kites");
    let held = ritornel_source::Batch {
        records: vec![ritornel_source::ImportRecord {
            source_key: b"again".to_vec(),
            played_at_ms: start,
            track: ritornel_source::TrackText {
                artist: "Moss Arcade".to_owned(),
                album: Some("Tin Weather".to_owned()),
                title: "Paper Kites".to_owned(),
            },
            ids: ritornel_source::Identifiers::default(),
            payload_json: "{}".to_owned(),
        }],
        span: ritornel_source::Span {
            from_ms: start,
            to_ms: start + 1000,
        },
        cursor: "{}".to_owned(),
    };
    let outcome = at
        .library
        .history()
        .ingest(Observations::Imports {
            account,
            batch: &held,
            full: true,
        })
        .unwrap();
    let IngestOutcome::Imports(stored) = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!((stored.new, stored.gone, stored.set_aside), (1, 1, 0));
    let excluded: i64 = at
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT count(*) FROM play_event WHERE excluded = 1",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(excluded, 0);
}

#[test]
fn an_outside_reader_joins_an_echo_under_corrected_names_to_its_play_from_the_export_alone() {
    use crate::Settled;
    use serde_json::Value;
    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start = (T0 + 10 * MINUTE) / 1000 * 1000;
    at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
    assert_eq!(
        at.library
            .history()
            .plan_deliveries(account, start - MINUTE)
            .unwrap(),
        1
    );
    let due = at
        .library
        .history()
        .take_due_deliveries(account, 0, 50)
        .unwrap();
    // Last.fm took it under another title, and the import brings it back so.
    at.library
        .history()
        .settle_deliveries(vec![(
            due[0].delivery,
            Settled::Accepted {
                artist: "Moss Arcade".to_owned(),
                title: "Paper Kites (Live)".to_owned(),
            },
        )])
        .unwrap();
    scrobble_of(
        &at,
        account,
        start / 1000,
        "Moss Arcade",
        "Paper Kites (Live)",
    );
    // The same scrobble again at Last.fm, as a repeat there makes: a play
    // of its own, as only one import echoes a listen.
    let repeat = ritornel_source::Batch {
        records: vec![ritornel_source::ImportRecord {
            source_key: b"repeat".to_vec(),
            played_at_ms: start,
            track: ritornel_source::TrackText {
                artist: "Moss Arcade".to_owned(),
                album: Some("Tin Weather".to_owned()),
                title: "Paper Kites (Live)".to_owned(),
            },
            ids: ritornel_source::Identifiers::default(),
            payload_json: "{}".to_owned(),
        }],
        span: ritornel_source::Span {
            from_ms: start,
            to_ms: start + 1000,
        },
        cursor: "{}".to_owned(),
    };
    at.library
        .history()
        .ingest(Observations::Imports {
            account,
            batch: &repeat,
            full: false,
        })
        .unwrap();

    let scratch = crate::testing::Scratch::new();
    let exported = at
        .library
        .history()
        .export_record(scratch.path(), T0 + 99 * MINUTE)
        .unwrap();
    assert_eq!(exported.deliveries, 1);

    // From here on, only what is in the folder, read as a program that
    // knows nothing of Ritornel would: an import is the echo of the
    // delivery to its own endpoint that may have arrived, sent at its
    // second, naming its track as sent or as the service took it.
    let observations = reading_an_export::lines(&scratch.path().join("observations.jsonl"));
    let deliveries = reading_an_export::lines(&scratch.path().join("deliveries.jsonl"));
    // The imports in the order of the file: of two that echo one listen,
    // the first joins its play.
    let imports: Vec<&Value> = observations
        .iter()
        .filter(|line| line["kind"] == "scrobble_import")
        .collect();
    assert_eq!(imports.len(), 2);
    let import = imports[0];
    let names = |artist: &Value, title: &Value| {
        (
            artist.as_str().unwrap_or_default().to_lowercase(),
            title.as_str().unwrap_or_default().to_lowercase(),
        )
    };
    let said = &import["scrobbleImport"];
    let theirs = names(&said["artist"], &said["title"]);
    let echoed: Vec<&Value> = deliveries
        .iter()
        .filter(|delivery| {
            delivery["destinationEndpointId"] == import["endpointId"]
                && ["sending", "accepted", "unknown"].contains(&delivery["state"].as_str().unwrap())
                && delivery["sentAtS"].as_i64().map(|s| s * 1000) == said["playedAtMs"].as_i64()
                && (names(&delivery["sent"]["artist"], &delivery["sent"]["title"]) == theirs
                    || names(
                        &delivery["accepted"]["artist"],
                        &delivery["accepted"]["title"],
                    ) == theirs)
        })
        .collect();
    assert_eq!(echoed.len(), 1);
    // Only the names Last.fm took say so: the names sent do not.
    assert_ne!(
        names(&echoed[0]["sent"]["artist"], &echoed[0]["sent"]["title"]),
        theirs
    );
    let listen = &echoed[0]["observation"];
    assert!(observations.iter().any(|line| line["kind"] == "capture"
        && line["endpointId"] == listen["endpointId"]
        && line["externalKey"] == listen["externalKey"]));
    assert_eq!(
        *echoed[0],
        serde_json::json!({
            "accepted": {
                "artist": "Moss Arcade",
                "title": "Paper Kites (Live)",
            },
            "attempts": 1,
            "createdAtMs": 1_794_777_260_000_i64,
            "destinationEndpointId": "endpoint_01a1e10280807495969798999a9b9c9d",
            "observation": {
                "endpointId": "endpoint_01a1e10280807869aa6b6c6d6e6f7071",
                "externalKey": "01010101010101010101010101010101",
            },
            "sent": {
                "album": "Tin Weather",
                "artist": "Moss Arcade",
                "durationMs": 240_000,
                "title": "Paper Kites",
                "trackNumber": 1,
            },
            "sentAtS": 1_794_777_000,
            "state": "accepted",
            "updatedAtMs": 1_794_777_260_000_i64,
        })
    );

    // What the reader derived is what the table says: the listen's play,
    // with the first import beside it, and the repeat as a play of its own.
    let plays = reading_an_export::table(&scratch.path().join("plays.csv"));
    assert_eq!(plays.len(), 2, "{plays:?}");
    let of = |external_key: &Value| {
        plays
            .iter()
            .find(|play| play["external_key"] == external_key.as_str().unwrap())
            .unwrap()
    };
    assert_eq!(
        of(&listen["externalKey"])["corroborated_by"],
        format!(
            "{}:{}",
            import["endpointId"].as_str().unwrap(),
            import["externalKey"].as_str().unwrap()
        )
    );
    assert_eq!(of(&imports[1]["externalKey"])["corroborated_by"], "");
}

fn scrobble_keyed(
    at: &Library,
    account: Id,
    source_key: &[u8],
    at_s: i64,
    artist: &str,
    title: &str,
) {
    let batch = ritornel_source::Batch {
        records: vec![ritornel_source::ImportRecord {
            source_key: source_key.to_vec(),
            played_at_ms: at_s * 1000,
            track: ritornel_source::TrackText {
                artist: artist.to_owned(),
                album: Some("Tin Weather".to_owned()),
                title: title.to_owned(),
            },
            ids: ritornel_source::Identifiers::default(),
            payload_json: "{}".to_owned(),
        }],
        span: ritornel_source::Span {
            from_ms: at_s * 1000,
            to_ms: at_s * 1000 + 1000,
        },
        cursor: "{}".to_owned(),
    };
    at.library
        .history()
        .ingest(Observations::Imports {
            account,
            batch: &batch,
            full: false,
        })
        .unwrap();
}

fn seed_metadata_claims(at: &Library) {
    use ritornel_domain::extract::{Claim, EXTRACTOR_VERSION, Scope, Source};

    let tracks: Vec<(Id, &'static str)> = at
        .tracks
        .iter()
        .zip(ALBUM.iter())
        .map(|((_, source_item, _), track)| (*source_item, track.title))
        .collect();
    at.library
        .write(
            WriteRequest {
                method: "test.claims",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::NONE),
            move |write| {
                let c = write.connection();
                for (source_item, title) in &tracks {
                    let rev_id: i64 = c.query_row(
                        "SELECT current_revision_id FROM source_item WHERE public_uuid = ?1",
                        [source_item.as_bytes().as_slice()],
                        |row| row.get(0),
                    )?;
                    let claims = vec![
                        Claim {
                            identifier: false,
                            scope: Scope::Recording,
                            name: "artist".to_owned(),
                            value: "Moss Arcade".to_owned(),
                            ordinal: 0,
                            source: Source::FileTags,
                        },
                        Claim {
                            identifier: false,
                            scope: Scope::Recording,
                            name: "title".to_owned(),
                            value: (*title).to_owned(),
                            ordinal: 0,
                            source: Source::FileTags,
                        },
                        Claim {
                            identifier: false,
                            scope: Scope::Release,
                            name: "album".to_owned(),
                            value: "Tin Weather".to_owned(),
                            ordinal: 0,
                            source: Source::FileTags,
                        },
                    ];
                    c.execute(
                        "INSERT INTO source_item_facts
                           (revision_id, extractor_version, claims_json, has_mbid,
                            has_original_date_year, rev)
                         VALUES (?1, ?2, ?3, 0, 0, ?4)
                         ON CONFLICT(revision_id) DO UPDATE SET
                           extractor_version = excluded.extractor_version,
                           claims_json = excluded.claims_json,
                           rev = excluded.rev",
                        (
                            rev_id,
                            EXTRACTOR_VERSION,
                            serde_json::to_string(&claims)?,
                            write.rev(),
                        ),
                    )?;
                }
                Ok(String::new())
            },
        )
        .unwrap();
}

#[test]
fn metadata_edit_refreshes_never_attempted_delivery_but_withdraws_attempted_delivery() {
    use crate::Settled;
    use ritornel_domain::library::Kind;

    let at = library();
    seed_metadata_claims(&at);
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start = (T0 + 10 * MINUTE) / 1000 * 1000;
    let first = at.listen(0x61, 0, start, 200_000);
    let second = at.listen(0x62, 0, start + 5_000, 200_000);
    at.send(&first, PlayRule::CURRENT);
    at.send(&second, PlayRule::CURRENT);
    assert_eq!(
        at.library
            .history()
            .plan_deliveries(account, start - MINUTE)
            .unwrap(),
        2
    );

    // Attempt only the first play and return it to pending via transient failure;
    // the second remains pending with attempts == 0.
    let attempted = at
        .library
        .history()
        .take_due_deliveries(account, start - MINUTE, 1)
        .unwrap();
    assert_eq!(attempted.len(), 1);
    at.library
        .history()
        .settle_deliveries(vec![(
            attempted[0].delivery,
            Settled::Later {
                detail: "service busy".to_owned(),
                at_ms: at.clock.now_ms(),
            },
        )])
        .unwrap();

    // Edit both the track appearance title and the release album.
    let appearance = at.tracks[0].0;
    let rel: Id = at
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT rel.public_uuid FROM track ta
                 JOIN release rel ON rel.id = ta.release_id
                 WHERE ta.public_uuid = ?1",
                [appearance.as_bytes().as_slice()],
                |row| Ok(Id::from_bytes(row.get(0)?)),
            )?)
        })
        .unwrap();
    at.library
        .set_metadata_edit(
            WriteRequest {
                method: "catalog.edit",
                command: None,
                client: None,
            },
            Kind::TrackAppearance,
            appearance,
            "title",
            "Paper Kites (Edited)",
        )
        .unwrap();
    at.library
        .set_metadata_edit(
            WriteRequest {
                method: "catalog.edit",
                command: None,
                client: None,
            },
            Kind::Release,
            rel,
            "album",
            "Tin Weather (Deluxe)",
        )
        .unwrap();

    // The already-attempted delivery is withdrawn (prior attempt may have
    // reached Last.fm); the never-attempted delivery refreshes in place and
    // is sent under the edited names.
    let due = at
        .library
        .history()
        .take_due_deliveries(account, start - MINUTE, 10)
        .unwrap();
    assert_eq!(due.len(), 1, "{due:?}");
    assert_eq!(due[0].timestamp_s, (start + 5_000) / 1000);
    assert_eq!(due[0].title, "Paper Kites (Edited)");
    assert_eq!(due[0].album.as_deref(), Some("Tin Weather (Deluxe)"));
    assert_eq!(
        at.library.history().delivery_counts(account).unwrap(),
        [("sending".to_owned(), 1), ("withdrawn".to_owned(), 1)]
    );
    // Withdrawn play is never re-planned.
    assert_eq!(
        at.library
            .history()
            .plan_deliveries(account, start - MINUTE)
            .unwrap(),
        0
    );

    // Settling the refreshed delivery and importing its echo joins cleanly.
    at.library
        .history()
        .settle_deliveries(vec![(
            due[0].delivery,
            Settled::Accepted {
                artist: due[0].artist.clone(),
                title: due[0].title.clone(),
            },
        )])
        .unwrap();
    scrobble_of(
        &at,
        account,
        due[0].timestamp_s,
        "Moss Arcade",
        "Paper Kites (Edited)",
    );
    assert_eq!(
        at.count("SELECT count(*) FROM play_event WHERE counts = 1"),
        2
    );
    let incremental = derived_history(&at.library.history()).unwrap();
    let dry = at.rebuild(PlayRule::CURRENT, true);
    assert_eq!(dry.changed, 0);
    at.rebuild(PlayRule::CURRENT, false);
    assert_eq!(derived_history(&at.library.history()).unwrap(), incremental);
}

#[test]
fn restore_reconciliation_covers_unplanned_listens_outbox_arrivals_interrupted_sends_and_plan_while_held()
 {
    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start = (T0 + 10 * MINUTE) / 1000 * 1000;

    // Listen E was mid-send (`sending`) when the backup was taken.
    let listen_e = at.listen(0x75, 0, start, 200_000);
    at.send(&listen_e, PlayRule::CURRENT);
    assert_eq!(
        at.library
            .history()
            .plan_deliveries(account, start - MINUTE)
            .unwrap(),
        1
    );
    let in_flight = at
        .library
        .history()
        .take_due_deliveries(account, start - MINUTE, 1)
        .unwrap();
    assert_eq!(in_flight.len(), 1);

    // Listens A, B, D are already in library.db BEFORE the backup, unplanned
    // (zero pending `history_delivery` rows at backup time).
    let listen_a = at.listen(0x71, 0, start + 10_000, 200_000);
    let listen_b = at.listen(0x72, 1, start + 20_000, 250_000);
    let listen_d = at.listen(0x74, 1, start + 40_000, 250_000);
    at.send(&listen_a, PlayRule::CURRENT);
    at.send(&listen_b, PlayRule::CURRENT);
    at.send(&listen_d, PlayRule::CURRENT);

    // Simulate backup hold creation: succeeds even with zero pending rows.
    let backup_at = at.clock.now_ms();
    at.library
        .write(
            WriteRequest {
                method: "test.backup",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                assert!(ritornel_history::hold_sending(
                    write.connection(),
                    backup_at
                )?);
                Ok(String::new())
            },
        )
        .unwrap();

    // Startup on the restored library abandons in-flight sends and stamps holds.
    assert_eq!(at.library.history().abandon_sending().unwrap(), 1);
    assert!(
        at.library
            .history()
            .opened_restored(Some(account))
            .unwrap()
            .is_some()
    );

    // Listen C arrives from a local staged listen or satellite outbox while
    // the hold is active (before `release_hold`).
    let listen_c = at.listen(0x73, 0, start + 30_000, 200_000);
    at.send(&listen_c, PlayRule::CURRENT);

    // While held, nothing may be taken to send.
    assert!(
        at.library
            .history()
            .take_due_deliveries(account, start - MINUTE, 50)
            .unwrap()
            .is_empty()
    );

    // Last.fm import returns A, B, C, and interrupted E (but NOT D).
    scrobble_keyed(
        &at,
        account,
        b"imp-e",
        start / 1000,
        "Moss Arcade",
        "Paper Kites",
    );
    scrobble_keyed(
        &at,
        account,
        b"imp-a",
        (start + 10_000) / 1000,
        "Moss Arcade",
        "Paper Kites",
    );
    scrobble_keyed(
        &at,
        account,
        b"imp-b",
        (start + 20_000) / 1000,
        "Moss Arcade",
        "Lanternfish",
    );
    scrobble_keyed(
        &at,
        account,
        b"imp-c",
        (start + 30_000) / 1000,
        "Moss Arcade",
        "Paper Kites",
    );

    // If the scrobbler calls `plan_deliveries` after an import batch commits
    // while the hold is still active, plays must stay pending (NOT withdrawn
    // as `ALREADY_SCROBBLED`) so `release_hold` reconciles them as accepted.
    assert_eq!(
        at.library
            .history()
            .plan_deliveries(account, start - MINUTE)
            .unwrap(),
        4
    );
    assert!(
        at.library
            .history()
            .take_due_deliveries(account, start - MINUTE, 50)
            .unwrap()
            .is_empty()
    );

    // Releasing the hold reconciles A, B, C to `accepted`; E's echo already
    // joined via `unknown`; D stays pending to be sent.
    assert!(
        at.library
            .history()
            .release_hold(account, FULL_READ)
            .unwrap()
    );
    assert_eq!(
        at.count("SELECT count(*) FROM play_event WHERE counts = 1"),
        5
    );
    assert_eq!(
        at.library
            .history()
            .lost_scrobbles(0, Some("someone"), true)
            .unwrap(),
        crate::LostScrobbles::default()
    );
    let due = at
        .library
        .history()
        .take_due_deliveries(account, start - MINUTE, 50)
        .unwrap();
    assert_eq!(
        due.iter().map(|d| d.timestamp_s).collect::<Vec<_>>(),
        [(start + 40_000) / 1000]
    );
    assert_eq!(
        at.library.history().delivery_counts(account).unwrap(),
        [
            ("accepted".to_owned(), 3),
            ("sending".to_owned(), 1),
            ("unknown".to_owned(), 1),
        ]
    );
    let incremental = derived_history(&at.library.history()).unwrap();
    at.rebuild(PlayRule::CURRENT, false);
    assert_eq!(derived_history(&at.library.history()).unwrap(), incremental);
}

#[test]
fn restore_reconciliation_matches_unplanned_without_prior_plan_and_edited_never_attempted_pending()
{
    use ritornel_domain::library::Kind;

    let at = library();
    seed_metadata_claims(&at);
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start = (T0 + 10 * MINUTE) / 1000 * 1000;

    // Listen 1: planned pending (`attempts == 0`), then title edited before backup.
    let listen1 = at.listen(0x81, 0, start, 200_000);
    at.send(&listen1, PlayRule::CURRENT);
    assert_eq!(
        at.library
            .history()
            .plan_deliveries(account, start - MINUTE)
            .unwrap(),
        1
    );
    at.library
        .set_metadata_edit(
            WriteRequest {
                method: "catalog.edit",
                command: None,
                client: None,
            },
            Kind::TrackAppearance,
            at.tracks[0].0,
            "title",
            "Paper Kites (Edited)",
        )
        .unwrap();

    // Listen 2: unplanned listen (never planned before `release_hold`).
    let listen2 = at.listen(0x82, 1, start + 10_000, 250_000);
    at.send(&listen2, PlayRule::CURRENT);

    let backup_at = at.clock.now_ms();
    at.library
        .write(
            WriteRequest {
                method: "test.backup",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                ritornel_history::hold_sending(write.connection(), backup_at)?;
                Ok(String::new())
            },
        )
        .unwrap();

    // Pre-restore server refreshed Listen 1 to "Paper Kites (Edited)" and sent
    // both Listen 1 and Listen 2 before the restore.
    scrobble_keyed(
        &at,
        account,
        b"imp-1",
        start / 1000,
        "Moss Arcade",
        "Paper Kites (Edited)",
    );
    scrobble_keyed(
        &at,
        account,
        b"imp-2",
        (start + 10_000) / 1000,
        "Moss Arcade",
        "Lanternfish",
    );

    // Without calling `plan_deliveries` first, `release_hold` reconciles both.
    assert!(
        at.library
            .history()
            .release_hold(account, FULL_READ)
            .unwrap()
    );
    assert_eq!(
        at.count("SELECT count(*) FROM play_event WHERE counts = 1"),
        2
    );
    assert_eq!(
        at.library.history().delivery_counts(account).unwrap(),
        [("accepted".to_owned(), 2)]
    );
    assert_eq!(
        at.library
            .history()
            .plan_deliveries(account, start - MINUTE)
            .unwrap(),
        0
    );
    assert!(
        at.library
            .history()
            .take_due_deliveries(account, start - MINUTE, 50)
            .unwrap()
            .is_empty()
    );
    let incremental = derived_history(&at.library.history()).unwrap();
    at.rebuild(PlayRule::CURRENT, false);
    assert_eq!(derived_history(&at.library.history()).unwrap(), incremental);
}

#[test]
fn restore_reconciliation_matches_never_attempted_pending_when_both_artist_and_title_change() {
    use ritornel_domain::library::Kind;

    let at = library();
    seed_metadata_claims(&at);
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start = (T0 + 10 * MINUTE) / 1000 * 1000;

    // Planned pending (`attempts == 0`) under "Moss Arcade" — "Paper Kites".
    let listen = at.listen(0x83, 0, start, 200_000);
    at.send(&listen, PlayRule::CURRENT);
    assert_eq!(
        at.library
            .history()
            .plan_deliveries(account, start - MINUTE)
            .unwrap(),
        1
    );

    // Change BOTH title and artist credit before backup so neither matches
    // the queued snapshot (`d.artist`, `d.title`). Update `artist_credit`
    // after `set_metadata_edit` so catalog reprojection does not reset it.
    at.library
        .set_metadata_edit(
            WriteRequest {
                method: "catalog.edit",
                command: None,
                client: None,
            },
            Kind::TrackAppearance,
            at.tracks[0].0,
            "title",
            "Frost Line",
        )
        .unwrap();
    at.library
        .write(
            WriteRequest {
                method: "catalog.edit",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::NONE),
            |write| {
                write.connection().execute(
                    "UPDATE artist_credit SET display_text = 'Night Orchard', rev = ?1",
                    [write.rev()],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    // Confirm queued delivery names are still old while current catalog names
    // have BOTH artist and title changed.
    let (queued_artist, queued_title, cur_artist, cur_title): (String, String, String, String) = at
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT d.artist, d.title, ac.display_text,
                        coalesce(ta.display_title, r.display_title)
                 FROM history_delivery d
                 JOIN play_event_observation peo ON peo.observation_id = d.observation_id
                 JOIN play_event pe ON pe.id = peo.play_event_id
                 JOIN recording r ON r.id = pe.recording_id
                 LEFT JOIN track ta ON ta.id = pe.track_id
                 JOIN artist_credit ac
                   ON ac.id = coalesce(ta.display_artist_credit_id, r.display_artist_credit_id)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?)
        })
        .unwrap();
    assert_eq!(
        (queued_artist.as_str(), queued_title.as_str()),
        ("Moss Arcade", "Paper Kites")
    );
    assert_eq!(
        (cur_artist.as_str(), cur_title.as_str()),
        ("Night Orchard", "Frost Line")
    );

    let backup_at = at.clock.now_ms();
    at.library
        .write(
            WriteRequest {
                method: "test.backup",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                ritornel_history::hold_sending(write.connection(), backup_at)?;
                Ok(String::new())
            },
        )
        .unwrap();

    // The pre-restore server refreshed the never-attempted delivery in place
    // and sent "Night Orchard" — "Frost Line" at `start / 1000`. A second
    // unrelated import in the same second blocks `corrected_track` fallback,
    // forcing an exact `same_track` match on BOTH refreshed artist and title.
    scrobble_keyed(
        &at,
        account,
        b"imp-both-edited",
        start / 1000,
        "Night Orchard",
        "Frost Line",
    );
    scrobble_keyed(
        &at,
        account,
        b"imp-unrelated-same-sec",
        start / 1000,
        "Other Artist",
        "Other Song",
    );

    assert!(
        at.library
            .history()
            .release_hold(account, FULL_READ)
            .unwrap()
    );
    // Our joined play plus the unrelated import = 2 counted plays.
    assert_eq!(
        at.count("SELECT count(*) FROM play_event WHERE counts = 1"),
        2
    );
    assert_eq!(
        at.library.history().delivery_counts(account).unwrap(),
        [("accepted".to_owned(), 1)]
    );
    let (reason_code, paired, accepted_artist, accepted_title): (
        Option<String>,
        Option<i64>,
        Option<String>,
        Option<String>,
    ) = at
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT reason_code, scrobble_observation_id, accepted_artist, accepted_title
                 FROM history_delivery",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?)
        })
        .unwrap();
    assert_eq!(reason_code.as_deref(), Some("restored"));
    assert!(paired.is_some());
    assert_eq!(accepted_artist.as_deref(), Some("Night Orchard"));
    assert_eq!(accepted_title.as_deref(), Some("Frost Line"));
    assert_eq!(
        at.library
            .history()
            .lost_scrobbles(0, Some("someone"), true)
            .unwrap(),
        crate::LostScrobbles::default()
    );
    assert_eq!(
        at.library
            .history()
            .plan_deliveries(account, start - MINUTE)
            .unwrap(),
        0
    );
    assert!(
        at.library
            .history()
            .take_due_deliveries(account, start - MINUTE, 50)
            .unwrap()
            .is_empty()
    );
    assert_eq!(at.rebuild(PlayRule::CURRENT, true).changed, 0);
}

#[test]
fn equal_second_distinct_listens_pair_echoes_one_to_one_without_duplicates() {
    use crate::Settled;

    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start_s = (T0 + 10 * MINUTE) / 1000;
    let start = start_s * 1000;

    // Part 1: Two distinct listens in the exact same second, both sent and
    // settled (one with an asymmetric service-corrected title), plus a third
    // pair in the next second where one is `unknown` after an interrupted send.
    let listen_a = at.listen(0x91, 0, start, 200_000);
    let listen_b = at.listen(0x92, 0, start + 250, 200_000);
    let listen_c = at.listen(0x93, 0, start + 5_000, 200_000);
    let listen_d = at.listen(0x94, 0, start + 5_300, 200_000);
    at.send(&listen_a, PlayRule::CURRENT);
    at.send(&listen_b, PlayRule::CURRENT);
    at.send(&listen_c, PlayRule::CURRENT);
    at.send(&listen_d, PlayRule::CURRENT);
    assert_eq!(
        at.library
            .history()
            .plan_deliveries(account, start - MINUTE)
            .unwrap(),
        4
    );

    // Same-second plays go out in separate batches.
    let batch1 = at
        .library
        .history()
        .take_due_deliveries(account, 0, 50)
        .unwrap();
    assert_eq!(batch1.len(), 2);
    at.library
        .history()
        .settle_deliveries(vec![
            (
                batch1[0].delivery,
                Settled::Accepted {
                    artist: "Moss Arcade".to_owned(),
                    title: "Paper Kites".to_owned(),
                },
            ),
            (batch1[1].delivery, Settled::Unknown("timed out".to_owned())),
        ])
        .unwrap();
    let batch2 = at
        .library
        .history()
        .take_due_deliveries(account, 0, 50)
        .unwrap();
    assert_eq!(batch2.len(), 2);
    at.library
        .history()
        .settle_deliveries(vec![
            (
                batch2[0].delivery,
                Settled::Accepted {
                    artist: "Moss Arcade".to_owned(),
                    title: "Paper Kites (Remastered)".to_owned(),
                },
            ),
            (
                batch2[1].delivery,
                Settled::Accepted {
                    artist: "Moss Arcade".to_owned(),
                    title: "Paper Kites".to_owned(),
                },
            ),
        ])
        .unwrap();

    // All four echoes return from Last.fm (asymmetric corrected title arrives
    // second on `start_s`, forcing augmenting-path pairing).
    scrobble_keyed(&at, account, b"eq-1", start_s, "Moss Arcade", "Paper Kites");
    scrobble_keyed(
        &at,
        account,
        b"eq-2",
        start_s,
        "Moss Arcade",
        "Paper Kites (Remastered)",
    );
    scrobble_keyed(
        &at,
        account,
        b"eq-3",
        start_s + 5,
        "Moss Arcade",
        "Paper Kites",
    );
    scrobble_keyed(
        &at,
        account,
        b"eq-4",
        start_s + 5,
        "Moss Arcade",
        "Paper Kites",
    );

    // Exactly 4 plays total, all 4 imports counted as echoes, and the `unknown`
    // delivery is cleared from `lost_scrobbles`.
    assert_eq!(
        at.count("SELECT count(*) FROM play_event WHERE counts = 1"),
        4
    );
    assert_eq!(
        at.library
            .history()
            .import_report(account, 10)
            .unwrap()
            .echoes,
        4
    );
    assert_eq!(
        at.library
            .history()
            .lost_scrobbles(0, Some("someone"), true)
            .unwrap(),
        crate::LostScrobbles::default()
    );

    // Part 2: Restore reconciliation of two equal-second listens where Last.fm
    // accepted both after the backup.
    let restore_s = start_s + 20;
    let listen_e = at.listen(0x95, 1, restore_s * 1000, 250_000);
    let listen_f = at.listen(0x96, 1, restore_s * 1000 + 400, 250_000);
    at.send(&listen_e, PlayRule::CURRENT);
    at.send(&listen_f, PlayRule::CURRENT);
    let backup_at = at.clock.now_ms();
    at.library
        .write(
            WriteRequest {
                method: "test.backup",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                ritornel_history::hold_sending(write.connection(), backup_at)?;
                Ok(String::new())
            },
        )
        .unwrap();
    scrobble_keyed(
        &at,
        account,
        b"eq-5",
        restore_s,
        "Moss Arcade",
        "Lanternfish",
    );
    scrobble_keyed(
        &at,
        account,
        b"eq-6",
        restore_s,
        "Moss Arcade",
        "Lanternfish",
    );
    assert!(
        at.library
            .history()
            .release_hold(account, FULL_READ)
            .unwrap()
    );

    assert_eq!(
        at.count("SELECT count(*) FROM play_event WHERE counts = 1"),
        6
    );
    assert_eq!(
        at.library
            .history()
            .import_report(account, 10)
            .unwrap()
            .echoes,
        6
    );
    assert!(
        at.library
            .history()
            .take_due_deliveries(account, 0, 50)
            .unwrap()
            .is_empty()
    );
    let incremental = derived_history(&at.library.history()).unwrap();
    let dry = at.rebuild(PlayRule::CURRENT, true);
    assert_eq!(dry.changed, 0);
    at.rebuild(PlayRule::CURRENT, false);
    assert_eq!(derived_history(&at.library.history()).unwrap(), incremental);
}

#[test]
fn restore_holds_are_isolated_per_account() {
    let at = library();
    let first = at
        .library
        .history()
        .ensure_service_account("lastfm", "first", None)
        .unwrap();
    let second = at
        .library
        .history()
        .ensure_service_account("lastfm", "second", None)
        .unwrap();
    let start = (T0 + 10 * MINUTE) / 1000 * 1000;
    let listen1 = at.listen(0xa1, 0, start, 200_000);
    let listen2 = at.listen(0xa2, 1, start + 10_000, 250_000);
    at.send(&listen1, PlayRule::CURRENT);
    at.send(&listen2, PlayRule::CURRENT);
    assert_eq!(
        at.library
            .history()
            .plan_deliveries(first, start - MINUTE)
            .unwrap(),
        2
    );
    assert_eq!(
        at.library
            .history()
            .plan_deliveries(second, start - MINUTE)
            .unwrap(),
        2
    );

    // A backup's copy holds every account.
    let backup_at = at.clock.now_ms();
    hold(&at, backup_at);
    assert!(
        at.library
            .history()
            .held_for_import(second)
            .unwrap()
            .is_some()
    );

    // Opening the restored library stamps each account's hold.
    let opened = at
        .library
        .history()
        .opened_restored(Some(first))
        .unwrap()
        .unwrap();
    assert_eq!(opened.taken_at_ms, backup_at);
    assert!(opened.since_ms.is_some());

    // Both accounts are held back initially.
    assert!(
        at.library
            .history()
            .take_due_deliveries(first, 0, 50)
            .unwrap()
            .is_empty()
    );
    assert!(
        at.library
            .history()
            .take_due_deliveries(second, 0, 50)
            .unwrap()
            .is_empty()
    );

    // Account 1 imports listen1 and releases its hold: only Account 1 unlocks.
    scrobble_keyed(
        &at,
        first,
        b"first-1",
        start / 1000,
        "Moss Arcade",
        "Paper Kites",
    );
    assert!(at.library.history().release_hold(first, FULL_READ).unwrap());
    assert_eq!(at.library.history().held_for_import(first).unwrap(), None);
    assert!(
        at.library
            .history()
            .held_for_import(second)
            .unwrap()
            .is_some()
    );

    // Account 1 now sends its remaining unsent play (listen2), while Account 2
    // remains held and sends nothing.
    let due_first = at
        .library
        .history()
        .take_due_deliveries(first, 0, 50)
        .unwrap();
    assert_eq!(
        due_first.iter().map(|d| d.timestamp_s).collect::<Vec<_>>(),
        [(start + 10_000) / 1000]
    );
    assert!(
        at.library
            .history()
            .take_due_deliveries(second, 0, 50)
            .unwrap()
            .is_empty()
    );

    // Account 2 imports listen2 and releases its hold: listen2 reconciles and
    // only listen1 remains to send for Account 2.
    scrobble_keyed(
        &at,
        second,
        b"second-2",
        (start + 10_000) / 1000,
        "Moss Arcade",
        "Lanternfish",
    );
    assert!(
        at.library
            .history()
            .release_hold(second, FULL_READ)
            .unwrap()
    );
    assert_eq!(at.library.history().held_for_import(second).unwrap(), None);
    let due_second = at
        .library
        .history()
        .take_due_deliveries(second, 0, 50)
        .unwrap();
    assert_eq!(
        due_second.iter().map(|d| d.timestamp_s).collect::<Vec<_>>(),
        [start / 1000]
    );
    assert_eq!(
        at.count("SELECT count(*) FROM play_event WHERE counts = 1"),
        2
    );
    let incremental = derived_history(&at.library.history()).unwrap();
    at.rebuild(PlayRule::CURRENT, false);
    assert_eq!(derived_history(&at.library.history()).unwrap(), incremental);
}

#[test]
fn restore_reconciliation_reconciles_staged_and_outbox_listens_even_across_a_reboot() {
    let at = library();
    let servers =
        ServerStore::open_in_memory(at.clock.clone(), Arc::new(CountingEntropy::default()))
            .unwrap();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start_s = (T0 + 10 * MINUTE) / 1000;
    let start = start_s * 1000;
    let open_id = Id::from_bytes([0xb1; 16]);
    let outbox_id = Id::from_bytes([0xb2; 16]);
    let (app0, item0, asset0) = at.tracks[0];
    let (app1, item1, asset1) = at.tracks[1];
    let (listener, server) = (at.listener, at.server.server_id);
    let old_boot = Id::from_bytes([0xb0; 16]);
    let new_boot = Id::from_bytes([0xb9; 16]);

    // Backup snapshot: one listen still open in `listen_staging` (heard long
    // enough to count), one finished listen sitting in `outbox`, and zero
    // rows in `library.db` (`history_observation` / `history_delivery`).
    servers
        .transact(move |tx, _, _| {
            tx.execute(
                "INSERT INTO observation_outbox (
                   observation_uuid, queue_entry_uuid, listener_uuid, played_on_server_uuid,
                   player_uuid,
                   track_uuid, audio_asset_uuid, copy_kind, source_item_uuid,
                   source_revision_number, started_at_ms, zone_name, started_mono_ms,
                   boot_uuid, start_reason, continues_observation_uuid, start_position_ms,
                   track_duration_ms, played_ms, heard_ranges_json, max_position_ms,
                   context_kind, shuffle, checkpoint_position_ms, checkpoint_at_ms,
                   checkpoint_mono_ms, end_position_ms, end_reason, ended_at_ms,
                   ended_mono_ms)
                 VALUES (?1, NULL, ?2, ?3, ?3, ?4, ?5, 'master', ?6, 1, ?7, 'America/New_York',
                   1000, ?8, 'user_pick', NULL, 0, ?9, 180000, '[[0,180000]]', 180000,
                   'album', 0, 180000, ?10, NULL, NULL, NULL, NULL, NULL)",
                rusqlite::params![
                    open_id.as_bytes(),
                    listener.as_bytes(),
                    server.as_bytes(),
                    app0.as_bytes(),
                    asset0.as_bytes(),
                    item0.as_bytes(),
                    start,
                    old_boot.as_bytes(),
                    ALBUM[0].length_ms,
                    start + 180_000,
                ],
            )?;
            tx.execute(
                "INSERT INTO observation_outbox (
                   observation_uuid, queue_entry_uuid, listener_uuid, played_on_server_uuid,
                   player_uuid,
                   track_uuid, audio_asset_uuid, copy_kind, source_item_uuid,
                   source_revision_number, started_at_ms, zone_name, started_mono_ms,
                   boot_uuid, start_reason, continues_observation_uuid, start_position_ms,
                   track_duration_ms, played_ms, heard_ranges_json, max_position_ms,
                   context_kind, shuffle, checkpoint_position_ms, checkpoint_at_ms,
                   checkpoint_mono_ms, end_position_ms, end_reason, ended_at_ms,
                   ended_mono_ms, next_attempt_at_ms, queued_at_ms)
                 VALUES (?1, NULL, ?2, ?3, ?3, ?4, ?5, 'master', ?6, 1, ?7, 'America/New_York',
                   20000, ?8, 'user_pick', NULL, 0, ?9, 200000, '[[0,200000]]', 200000,
                   'album', 0, 200000, ?10, NULL, 200000, 'finished', ?10, NULL, ?10, ?10)",
                rusqlite::params![
                    outbox_id.as_bytes(),
                    listener.as_bytes(),
                    server.as_bytes(),
                    app1.as_bytes(),
                    asset1.as_bytes(),
                    item1.as_bytes(),
                    start + 20_000,
                    old_boot.as_bytes(),
                    ALBUM[1].length_ms,
                    start + 220_000,
                ],
            )?;
            Ok(())
        })
        .unwrap();

    // Backup creates per-account hold even with zero library observations.
    let backup_at = start + 230_000;
    at.library
        .write(
            WriteRequest {
                method: "test.backup",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                assert!(ritornel_history::hold_sending(
                    write.connection(),
                    backup_at
                )?);
                Ok(String::new())
            },
        )
        .unwrap();

    // Restore after a reboot (`new_boot != old_boot`) with a +3s sender wall
    // clock skew (within `SKEW_TOLERANCE_MS`): close crashed listens and drain
    // outbox before Last.fm import runs. Both listens land as `server_wall`,
    // with `open_id` shifted 3 seconds off Last.fm's original `hub_age` second.
    let restored_at = start + 300_000;
    at.clock.set(restored_at);
    assert!(
        at.library
            .history()
            .opened_restored(Some(account))
            .unwrap()
            .is_some()
    );
    assert_eq!(close_crashed_listens(&servers).unwrap(), [open_id]);
    let stamps = SendStamps {
        sent_at_ms: restored_at + 3_000,
        sent_mono_ms: 5_000,
        sent_boot: new_boot,
    };
    let history = at.library.history();
    let delivered = deliver_listens_to(
        &servers,
        &Destination {
            library: at.library.library_id(),
            ingest: &|record| match history.ingest_listen(record, stamps, None)? {
                Ingested::Stored(_) => Ok(DeliveryOutcome::Stored),
                Ingested::Duplicate => Ok(DeliveryOutcome::Duplicate),
                Ingested::Conflict => Ok(DeliveryOutcome::Conflict),
            },
        },
        &*at.clock,
        &|| Ok(()),
        MAX_BACKOFF_MS,
        &|| false,
    )
    .unwrap();
    assert_eq!(delivered.delivered.len(), 2);
    assert_eq!(
        at.count("SELECT count(*) FROM play_event WHERE clock_basis = 'server_wall'"),
        2
    );

    // Pre-restore server (still on `old_boot`, dated by `hub_age`) had
    // scrobbled `open_id` at `start_s - 3` (3 seconds earlier than the skewed
    // wall clock) and `outbox_id` at `start_s + 20`. `release_hold` reconciles
    // both `server_wall` plays within their `time_precision_ms` window instead
    // of leaving duplicates.
    scrobble_keyed(
        &at,
        account,
        b"rb-1",
        start_s - 3,
        "Moss Arcade",
        "Paper Kites",
    );
    scrobble_keyed(
        &at,
        account,
        b"rb-2",
        start_s + 20,
        "Moss Arcade",
        "Lanternfish",
    );
    assert!(
        at.library
            .history()
            .release_hold(account, FULL_READ)
            .unwrap()
    );
    assert_eq!(
        at.count("SELECT count(*) FROM play_event WHERE counts = 1"),
        2
    );
    assert_eq!(
        at.library.history().delivery_counts(account).unwrap(),
        [("accepted".to_owned(), 2)]
    );
    let incremental = derived_history(&at.library.history()).unwrap();
    let dry = at.rebuild(PlayRule::CURRENT, true);
    assert_eq!(dry.changed, 0);
    at.rebuild(PlayRule::CURRENT, false);
    assert_eq!(derived_history(&at.library.history()).unwrap(), incremental);
}

#[test]
fn attempted_pending_delivery_is_still_sent_when_only_duration_changes() {
    use crate::Settled;

    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start = (T0 + 10 * MINUTE) / 1000 * 1000;
    let listen = at.listen(0xc1, 0, start, 200_000);
    at.send(&listen, PlayRule::CURRENT);
    assert_eq!(
        at.library
            .history()
            .plan_deliveries(account, start - MINUTE)
            .unwrap(),
        1
    );
    let first_try = at
        .library
        .history()
        .take_due_deliveries(account, 0, 10)
        .unwrap();
    assert_eq!(first_try.len(), 1);
    at.library
        .history()
        .settle_deliveries(vec![(
            first_try[0].delivery,
            Settled::Later {
                detail: "daily limit".to_owned(),
                at_ms: at.clock.now_ms(),
            },
        )])
        .unwrap();

    // Simulate a duration-only change on the derived play while track names
    // stay identical: the retried delivery must still be sent, not withdrawn.
    at.library
        .write(
            WriteRequest {
                method: "test.duration",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::STATS),
            |write| {
                write.connection().execute(
                    "UPDATE play_event SET track_duration_ms = track_duration_ms + 1000",
                    [],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let retry = at
        .library
        .history()
        .take_due_deliveries(account, 0, 10)
        .unwrap();
    assert_eq!(retry.len(), 1, "{retry:?}");
    assert_eq!(retry[0].delivery, first_try[0].delivery);
}

#[test]
fn restore_matching_maximizes_equal_second_pairs_when_one_pending_delivery_was_edited() {
    use ritornel_domain::library::Kind;

    let at = library();
    seed_metadata_claims(&at);
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start_s = (T0 + 10 * MINUTE) / 1000;
    let start = start_s * 1000;

    // Two pending deliveries at the exact same second:
    // D1 queued as "Paper Kites" (track 0), then track 0's title is edited to
    // "Lanternfish"; D2 queued as "Lanternfish" (track 1).
    let d1_listen = at.listen(0xc2, 0, start, 200_000);
    let d2_listen = at.listen(0xc3, 1, start + 200, 250_000);
    at.send(&d1_listen, PlayRule::CURRENT);
    at.send(&d2_listen, PlayRule::CURRENT);
    assert_eq!(
        at.library
            .history()
            .plan_deliveries(account, start - MINUTE)
            .unwrap(),
        2
    );
    at.library
        .set_metadata_edit(
            WriteRequest {
                method: "catalog.edit",
                command: None,
                client: None,
            },
            Kind::TrackAppearance,
            at.tracks[0].0,
            "title",
            "Lanternfish",
        )
        .unwrap();

    let backup_at = at.clock.now_ms();
    at.library
        .write(
            WriteRequest {
                method: "test.backup",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                ritornel_history::hold_sending(write.connection(), backup_at)?;
                Ok(String::new())
            },
        )
        .unwrap();

    // Last.fm returns both "Paper Kites" (D1 sent before edit) and
    // "Lanternfish" (D2). Each is looked up under the names it was queued
    // with, so D1 takes "Paper Kites" and D2 "Lanternfish".
    scrobble_keyed(
        &at,
        account,
        b"max-1",
        start_s,
        "Moss Arcade",
        "Paper Kites",
    );
    scrobble_keyed(
        &at,
        account,
        b"max-2",
        start_s,
        "Moss Arcade",
        "Lanternfish",
    );
    assert!(
        at.library
            .history()
            .release_hold(account, FULL_READ)
            .unwrap()
    );
    assert_eq!(
        at.count("SELECT count(*) FROM play_event WHERE counts = 1"),
        2
    );
    assert_eq!(
        at.library.history().delivery_counts(account).unwrap(),
        [("accepted".to_owned(), 2)]
    );
    assert!(
        at.library
            .history()
            .take_due_deliveries(account, 0, 50)
            .unwrap()
            .is_empty()
    );
    let incremental = derived_history(&at.library.history()).unwrap();
    let dry = at.rebuild(PlayRule::CURRENT, true);
    assert_eq!(dry.changed, 0);
    at.rebuild(PlayRule::CURRENT, false);
    assert_eq!(derived_history(&at.library.history()).unwrap(), incremental);
}

#[test]
fn satellite_listen_arriving_after_release_hold_reconciles_without_duplicates() {
    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start_s = (T0 + 10 * MINUTE) / 1000;
    let start = start_s * 1000;

    // Backup taken while offline satellite holds listens in its outbox.
    let backup_at = start + 60_000;
    at.clock.set(backup_at);
    at.library
        .write(
            WriteRequest {
                method: "test.backup",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                assert!(ritornel_history::hold_sending(
                    write.connection(),
                    backup_at
                )?);
                Ok(String::new())
            },
        )
        .unwrap();

    // Hub starts, syncs from Last.fm, and releases its hold BEFORE the
    // satellite reconnects. Last.fm already has two scrobbles that the
    // pre-restore hub sent from that satellite.
    let reconciled_at = start + 120_000;
    at.clock.set(reconciled_at);
    assert!(
        at.library
            .history()
            .opened_restored(Some(account))
            .unwrap()
            .is_some()
    );
    scrobble_keyed(
        &at,
        account,
        b"sat-1",
        start_s,
        "Moss Arcade",
        "Paper Kites",
    );
    scrobble_keyed(
        &at,
        account,
        b"sat-2",
        start_s + 20,
        "Moss Arcade",
        "Lanternfish",
    );
    assert!(
        at.library
            .history()
            .release_hold(account, FULL_READ)
            .unwrap()
    );
    assert_eq!(at.library.history().held_for_import(account).unwrap(), None);

    // Satellite reconnects later and delivers:
    // 1. `sat_exact` (hub_age, exact second match with `sat-1`)
    // 2. `sat_skewed` (rebooted satellite -> server_wall +3s skew matching `sat-2`)
    // 3. `sat_unsent` (before backup, never reached Last.fm -> must still scrobble)
    // 4. `sat_new` (played AFTER `reconciled_at` -> outside restore window)
    let sat_exact = at.listen(0xd1, 0, start, 200_000);
    at.clock.set(reconciled_at + 5 * MINUTE);
    ingest_listen_by(
        &at.library.history(),
        &sat_exact,
        SendStamps {
            sent_at_ms: reconciled_at + 5 * MINUTE,
            sent_mono_ms: sat_exact.started_mono_ms + (reconciled_at + 5 * MINUTE - start),
            sent_boot: BOOT,
        },
        PlayRule::CURRENT,
    )
    .unwrap();

    let sat_skewed = at.listen(0xd2, 1, (start_s + 23) * 1000, 250_000);
    ingest_listen_by(
        &at.library.history(),
        &sat_skewed,
        SendStamps {
            sent_at_ms: reconciled_at + 5 * MINUTE + 3_000,
            sent_mono_ms: 10_000,
            sent_boot: Id::from_bytes([0xde; 16]),
        },
        PlayRule::CURRENT,
    )
    .unwrap();

    let sat_unsent = at.listen(0xd3, 0, start + 40_000, 200_000);
    ingest_listen_by(
        &at.library.history(),
        &sat_unsent,
        SendStamps {
            sent_at_ms: reconciled_at + 5 * MINUTE,
            sent_mono_ms: sat_unsent.started_mono_ms
                + (reconciled_at + 5 * MINUTE - (start + 40_000)),
            sent_boot: BOOT,
        },
        PlayRule::CURRENT,
    )
    .unwrap();

    let sat_new = at.listen(0xd4, 1, reconciled_at + 60_000, 250_000);
    at.clock.set(reconciled_at + 6 * MINUTE);
    ingest_listen_by(
        &at.library.history(),
        &sat_new,
        SendStamps {
            sent_at_ms: reconciled_at + 6 * MINUTE,
            sent_mono_ms: sat_new.started_mono_ms + 5 * MINUTE,
            sent_boot: BOOT,
        },
        PlayRule::CURRENT,
    )
    .unwrap();

    // `sat_exact` and `sat_skewed` reconciled immediately on ingest -> 4 plays
    // total (not 6!), and only `sat_unsent` and `sat_new` are planned/sent.
    assert_eq!(
        at.count("SELECT count(*) FROM play_event WHERE counts = 1"),
        4
    );
    assert_eq!(
        at.library.history().delivery_counts(account).unwrap(),
        [("accepted".to_owned(), 2)]
    );
    assert_eq!(
        at.library
            .history()
            .plan_deliveries(account, start - MINUTE)
            .unwrap(),
        2
    );
    let due = at
        .library
        .history()
        .take_due_deliveries(account, start - MINUTE, 50)
        .unwrap();
    assert_eq!(
        due.iter().map(|d| d.timestamp_s).collect::<Vec<_>>(),
        [(start + 40_000) / 1000, (reconciled_at + 60_000) / 1000]
    );
    let incremental = derived_history(&at.library.history()).unwrap();
    let dry = at.rebuild(PlayRule::CURRENT, true);
    assert_eq!(dry.changed, 0);
    at.rebuild(PlayRule::CURRENT, false);
    assert_eq!(derived_history(&at.library.history()).unwrap(), incremental);
}

#[test]
fn excluded_shifted_read_import_cannot_hijack_restore_or_suppress_scrobbling() {
    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start_s = (T0 + 10 * MINUTE) / 1000;
    let start = start_s * 1000;

    // A scrobble previously set aside as a `shifted_read` duplicate sits at `start_s`.
    scrobble_keyed(
        &at,
        account,
        b"dup-1",
        start_s,
        "Moss Arcade",
        "Paper Kites",
    );
    let dup_obs: i64 = at
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT id FROM history_observation WHERE kind = 'scrobble_import'",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    at.library
        .write(
            WriteRequest {
                method: "test.exclude_dup",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                exclude(
                    write,
                    &[dup_obs],
                    "shifted duplicate",
                    Some("shifted_read"),
                    PlayRule::CURRENT,
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    // A real local listen at the same second is backed up and restored.
    let listen = at.listen(0xe1, 0, start, 200_000);
    at.send(&listen, PlayRule::CURRENT);
    let backup_at = at.clock.now_ms();
    at.library
        .write(
            WriteRequest {
                method: "test.backup",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                ritornel_history::hold_sending(write.connection(), backup_at)?;
                Ok(String::new())
            },
        )
        .unwrap();

    // Releasing the hold must NOT match the excluded duplicate (which would
    // falsely mark the delivery accepted and propagate `excluded = 1` onto
    // the local listen).
    assert!(
        at.library
            .history()
            .release_hold(account, FULL_READ)
            .unwrap()
    );
    assert_eq!(
        at.count("SELECT count(*) FROM play_event WHERE counts = 1 AND excluded = 0"),
        1
    );
    assert!(
        at.library
            .history()
            .delivery_counts(account)
            .unwrap()
            .is_empty()
    );

    // Planning and taking deliveries must NOT suppress the listen via
    // `already_scrobbled` against the excluded duplicate either.
    assert_eq!(
        at.library
            .history()
            .plan_deliveries(account, start - MINUTE)
            .unwrap(),
        1
    );
    let due = at
        .library
        .history()
        .take_due_deliveries(account, start - MINUTE, 10)
        .unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].timestamp_s, start_s);

    // Transitioning the delivery to `sending` (and later `accepted`) triggers
    // `rederive_delivery`: the `shifted_read` duplicate must NOT pair as its
    // echo or propagate `excluded = 1` onto the genuine local listen.
    assert_eq!(
        at.count("SELECT count(*) FROM play_event WHERE counts = 1 AND excluded = 0"),
        1
    );
    assert_eq!(
        at.count("SELECT count(*) FROM play_event WHERE excluded = 1"),
        1
    );
    at.library
        .history()
        .settle_deliveries(vec![(
            due[0].delivery,
            crate::Settled::Accepted {
                artist: "Moss Arcade".to_owned(),
                title: "Paper Kites".to_owned(),
            },
        )])
        .unwrap();
    assert_eq!(
        at.count("SELECT count(*) FROM play_event WHERE counts = 1 AND excluded = 0"),
        1
    );
    let incremental = derived_history(&at.library.history()).unwrap();
    let dry = at.rebuild(PlayRule::CURRENT, true);
    assert_eq!(dry.changed, 0);
    at.rebuild(PlayRule::CURRENT, false);
    assert_eq!(derived_history(&at.library.history()).unwrap(), incremental);
}

#[test]
fn zone_periods_that_cannot_be_told_apart_or_end_as_they_begin_are_refused_and_nothing_changes() {
    let at = library();
    let period = |zone: &str, from_ms: Option<i64>, to_ms: Option<i64>| ZonePeriodRow {
        zone_name: zone.to_owned(),
        from_ms,
        to_ms,
    };
    let set = |periods: Vec<ZonePeriodRow>| {
        at.library.history().set_zone_periods(
            WriteRequest {
                method: "history.setTimeZones",
                command: None,
                client: None,
            },
            at.listener,
            None,
            periods,
            |changed| changed.to_string(),
        )
    };
    // Periods that overlap are what a person sets: one from a day on, and
    // a trip inside it. The one that began last holds.
    let kept = vec![
        period("Europe/London", None, None),
        period("America/New_York", Some(T0), None),
        period("Asia/Tokyo", Some(T0 + MINUTE), Some(T0 + 60 * MINUTE)),
    ];
    set(kept.clone()).unwrap();
    let refused = [
        vec![period("Europe/London", Some(T0), Some(T0 - 1))],
        vec![period("Europe/London", Some(T0), Some(T0))],
        vec![
            period("Europe/London", Some(T0), None),
            period("Europe/Paris", Some(T0), None),
        ],
        vec![
            period("Europe/London", None, None),
            period("Europe/Paris", None, None),
        ],
        vec![
            period("Europe/London", Some(T0), Some(T0 + MINUTE)),
            period("Europe/London", Some(T0), Some(T0 + MINUTE)),
        ],
        vec![period("Invented/Harbour", None, None)],
    ];
    let rows = || {
        at.library
            .read(|connection| {
                Ok(connection.query_row(
                    "SELECT group_concat(zone_periods_json || ':' || zones_rev) FROM listener",
                    [],
                    |row| row.get::<_, String>(0),
                )?)
            })
            .unwrap()
    };
    let before = rows();
    for periods in refused {
        let error = set(periods.clone()).unwrap_err();
        assert!(matches!(error, Error::Invalid(_)), "{periods:?}: {error}");
    }
    // Nothing of a refused set was written.
    assert_eq!(rows(), before);
    let mut read = at
        .library
        .history()
        .zone_periods_of(at.listener)
        .unwrap()
        .periods;
    let mut expected = kept;
    read.sort_by(|a, b| a.zone_name.cmp(&b.zone_name));
    expected.sort_by(|a, b| a.zone_name.cmp(&b.zone_name));
    assert_eq!(read, expected);
}

/// An `INSERT OR REPLACE`, or an `UPDATE OR REPLACE`, removes the row it
/// replaces without its delete trigger, which SQLite does not fire for it: on a table whose rows are
/// kept, with a `_no_delete` trigger and no `_no_replace` one, it would
/// silently rewrite what is meant never to change. No statement of the
/// engine's or the server's does. A table with a `_no_replace` trigger
/// refuses it itself, which its own tests show.
#[test]
fn no_statement_replaces_a_row_of_a_table_that_keeps_its_rows() {
    let at = library();
    let kept: std::collections::BTreeSet<String> = at
        .library
        .read(|connection| {
            let mut statement = connection.prepare(
                "SELECT tbl_name FROM sqlite_master WHERE type = 'trigger'
                 GROUP BY tbl_name
                 HAVING sum(name LIKE '%\\_no\\_delete' ESCAPE '\\') > 0
                    AND sum(name LIKE '%\\_no\\_replace' ESCAPE '\\') = 0",
            )?;
            let rows = statement.query_map([], |row| row.get(0))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap();
    for table in [
        "history_observation",
        "history_observation_raw",
        "source_item_revision",
    ] {
        assert!(kept.contains(table), "{table} keeps its rows: {kept:?}");
    }
    let mut found = Vec::new();
    for top in ["src", "../../apps/server/src"] {
        let mut todo = vec![PathBuf::from(top)];
        while let Some(dir) = todo.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    todo.push(path);
                    continue;
                }
                if path.extension().is_none_or(|extension| extension != "rs")
                    || path.file_name().is_some_and(|n| n == "schema_snapshot.rs")
                {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap().to_ascii_lowercase();
                let words: Vec<&str> = text
                    .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .filter(|word| !word.is_empty())
                    .collect();
                let replaced = (words.windows(3))
                    .filter_map(|at| match at {
                        ["replace", "into", table] => Some(*table),
                        _ => None,
                    })
                    .chain(words.windows(4).filter_map(|at| match at {
                        ["update", "or", "replace", table] => Some(*table),
                        _ => None,
                    }));
                for table in replaced.filter(|table| kept.contains(*table)) {
                    found.push(format!("{}: {table}", path.display()));
                }
            }
        }
    }
    assert!(found.is_empty(), "{found:#?}");
}

#[test]
fn zone_periods_an_older_build_took_are_answered_from_their_receipt() {
    let at = library();
    let request = || WriteRequest {
        method: "history.setTimeZones",
        command: Some(crate::Command {
            id: Id::from_bytes([0x5a; 16]),
            fingerprint: crate::Fingerprint::of("history.setTimeZones", b"two alike"),
        }),
        client: None,
    };
    // An older build took two periods of the same span.
    at.library
        .write(
            request().scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            |_| Ok("3".to_owned()),
        )
        .unwrap();
    let alike = |zone: &str| ZonePeriodRow {
        zone_name: zone.to_owned(),
        from_ms: Some(T0),
        to_ms: None,
    };
    let set = |request| {
        let periods = vec![alike("Europe/London"), alike("Europe/Paris")];
        at.library
            .history()
            .set_zone_periods(request, at.listener, None, periods, |changed| {
                changed.to_string()
            })
    };
    assert_eq!(set(request()).unwrap(), "3");
    // The same periods in a command of its own are refused, and leave no
    // receipt: the command, put right, is taken.
    let fresh = || WriteRequest {
        command: Some(crate::Command {
            id: Id::from_bytes([0x5b; 16]),
            fingerprint: crate::Fingerprint::of("history.setTimeZones", b"two alike"),
        }),
        ..request()
    };
    assert!(matches!(set(fresh()), Err(Error::Invalid(_))));
    assert_eq!(
        at.library.history().zone_periods_of(at.listener).unwrap(),
        crate::ListenerZones::default()
    );
    at.library
        .history()
        .set_zone_periods(
            fresh(),
            at.listener,
            None,
            vec![alike("Europe/Paris")],
            |changed| changed.to_string(),
        )
        .unwrap();
}

#[test]
fn zone_periods_are_kept_on_disk_by_zone_name() {
    let at = library();
    at.library
        .history()
        .set_zone_periods(
            WriteRequest {
                method: "history.setTimeZones",
                command: None,
                client: None,
            },
            at.listener,
            None,
            vec![ZonePeriodRow {
                zone_name: "Europe/London".to_owned(),
                from_ms: Some(T0),
                to_ms: None,
            }],
            |changed| changed.to_string(),
        )
        .unwrap();
    let kept: String = at
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT zone_periods_json FROM listener WHERE public_uuid = ?1",
                [at.listener.as_bytes()],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(
        kept,
        format!(r#"[{{"zoneName":"Europe/London","fromMs":{T0},"toMs":null}}]"#)
    );
}

#[test]
fn a_set_decided_on_zones_that_have_changed_since_is_refused_and_a_replay_is_not() {
    let at = library();
    let zone = |zone: &str| {
        vec![ZonePeriodRow {
            zone_name: zone.to_owned(),
            from_ms: None,
            to_ms: None,
        }]
    };
    let set = |key: u8, expected: Option<i64>, periods: Vec<ZonePeriodRow>| {
        at.library.history().set_zone_periods(
            WriteRequest {
                method: "history.setTimeZones",
                command: Some(crate::Command {
                    id: Id::from_bytes([key; 16]),
                    fingerprint: crate::Fingerprint::of("history.setTimeZones", &[key]),
                }),
                client: None,
            },
            at.listener,
            expected,
            periods,
            |changed| changed.to_string(),
        )
    };
    let now = || at.library.history().zone_periods_of(at.listener).unwrap();
    let library_revision = || at.library.meta().unwrap().revision;

    // With no zones set, the revision is 0.
    assert_eq!(now().revision, 0);
    set(1, Some(0), zone("Europe/London")).unwrap();
    let first = now();
    assert_eq!(first.periods, zone("Europe/London"));
    assert_eq!(first.revision, library_revision());

    // Another client moves them on.
    set(2, Some(first.revision), zone("Europe/Paris")).unwrap();
    let second = now();
    assert!(second.revision > first.revision);

    // A set decided on what the first read is refused, says where they are
    // now, and takes no revision and no receipt.
    let before = library_revision();
    for stale in [0, first.revision, second.revision + 1] {
        let refused = set(3, Some(stale), zone("Asia/Tokyo"));
        assert!(
            matches!(refused, Err(Error::StaleZones { current }) if current == second.revision),
            "{refused:?}"
        );
    }
    assert_eq!(now(), second);
    assert_eq!(library_revision(), before);

    // A command carried out before is answered from its receipt, though the
    // revision it named is long past.
    set(1, Some(0), zone("Europe/London")).unwrap();
    assert_eq!(now(), second);
    assert_eq!(library_revision(), before);

    // The refused command, decided again, is taken; and one that names no
    // revision replaces whatever is there.
    set(3, Some(second.revision), zone("Asia/Tokyo")).unwrap();
    assert_eq!(now().periods, zone("Asia/Tokyo"));
    // The same zones set again are a change of their own.
    let again = now().revision;
    set(4, Some(again), zone("Asia/Tokyo")).unwrap();
    assert!(now().revision > again);
}

#[test]
fn clearing_the_zones_moves_their_revision_on_so_none_read_before_is_not_none_read_after() {
    let at = library();
    let set = |key: u8, expected: Option<i64>, zones: &[&str]| {
        at.library.history().set_zone_periods(
            WriteRequest {
                method: "history.setTimeZones",
                command: Some(crate::Command {
                    id: Id::from_bytes([key; 16]),
                    fingerprint: crate::Fingerprint::of("history.setTimeZones", &[key]),
                }),
                client: None,
            },
            at.listener,
            expected,
            zones
                .iter()
                .map(|zone| ZonePeriodRow {
                    zone_name: (*zone).to_owned(),
                    from_ms: None,
                    to_ms: None,
                })
                .collect(),
            |changed| changed.to_string(),
        )
    };
    let now = || at.library.history().zone_periods_of(at.listener).unwrap();

    // One client reads none.
    assert_eq!(now(), crate::ListenerZones::default());
    // Another adds one, and clears them.
    set(1, Some(0), &["Europe/London"]).unwrap();
    let added = now().revision;
    set(2, Some(added), &[]).unwrap();
    let cleared = now();
    assert!(cleared.periods.is_empty());
    assert!(cleared.revision > added);
    assert_eq!(cleared.revision, at.library.meta().unwrap().revision);

    // The first, whose none is not this none, is told where they are.
    let refused = set(3, Some(0), &["Asia/Tokyo"]);
    assert!(
        matches!(refused, Err(Error::StaleZones { current }) if current == cleared.revision),
        "{refused:?}"
    );
    // A set that was taken before is still answered from its receipt.
    set(1, Some(0), &["Europe/London"]).unwrap();
    assert_eq!(now(), cleared);
    // Decided on the zones as they are, it is taken.
    set(4, Some(cleared.revision), &["Asia/Tokyo"]).unwrap();
    assert!(now().revision > cleared.revision);

    // The listener's row is stamped with the write that changed it.
    let stamped: bool = at
        .library
        .read(|connection| {
            Ok(connection
                .query_row("SELECT rev = zones_rev FROM listener", [], |row| row.get(0))?)
        })
        .unwrap();
    assert!(stamped);
}

const HOUR: i64 = 60 * MINUTE;

const FULL_READ: ritornel_source::Span = ritornel_source::Span {
    from_ms: 0,
    to_ms: i64::MAX,
};

/// What an import that began at `began_ms` and read a fortnight whole shows.
fn fortnight(began_ms: i64) -> Option<ritornel_source::Span> {
    Some(ritornel_source::Span {
        from_ms: began_ms - 14 * 24 * HOUR,
        to_ms: began_ms,
    })
}

/// A library whose plays at these seconds after `start` were sent and never
/// answered, all of one track, with the account and `start`.
fn unanswered(after_s: &[i64]) -> (Library, Id, i64) {
    let at = library();
    let account = at
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start = T0 + 10 * MINUTE;
    for (key, after_s) in after_s.iter().enumerate() {
        at.send(
            &at.listen(
                u8::try_from(key).unwrap() + 1,
                0,
                start + after_s * 1000,
                200_000,
            ),
            PlayRule::CURRENT,
        );
    }
    let planned = at.library.history().plan_deliveries(account, 0).unwrap();
    assert_eq!(planned, after_s.len());
    at.clock.set(start + HOUR);
    let mut taken = 0;
    while taken < planned {
        let due = at
            .library
            .history()
            .take_due_deliveries(account, 0, 50)
            .unwrap();
        assert!(!due.is_empty());
        taken += due.len();
        at.library
            .history()
            .settle_deliveries(
                due.iter()
                    .map(|due| {
                        (
                            due.delivery,
                            crate::Settled::Unknown("no answer".to_owned()),
                        )
                    })
                    .collect(),
            )
            .unwrap();
    }
    (at, account, start)
}

/// Runs the recheck as after an import that began now.
fn recheck_now(at: &Library, account: Id, from_ms: Option<i64>) -> usize {
    let now = crate::Clock::now_ms(&*at.clock);
    at.library
        .history()
        .recheck_unknown_deliveries(account, fortnight(now), from_ms, None)
        .unwrap()
}

fn due_seconds(at: &Library, account: Id) -> Vec<i64> {
    at.library
        .history()
        .take_due_deliveries(account, 0, 50)
        .unwrap()
        .into_iter()
        .map(|due| due.timestamp_s)
        .collect()
}

fn unknown_lost(at: &Library) -> u64 {
    at.library
        .history()
        .lost_scrobbles(i64::MIN, Some("someone"), true)
        .unwrap()
        .unknown
        .map_or(0, |failing| failing.count)
}

#[test]
fn a_scrobble_never_answered_is_sent_again_once_an_import_shows_the_service_does_not_have_it() {
    use crate::Settled;

    let (at, account, start) = unanswered(&[0]);
    assert!(due_seconds(&at, account).is_empty());
    assert_eq!(unknown_lost(&at), 1);
    // An import that began too soon after, one that did not read its
    // second, one that showed nothing and one with scrobbling off.
    at.clock.set(start + 2 * HOUR - 1);
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    at.clock.set(start + 2 * HOUR);
    let now = start + 2 * HOUR;
    for read in [
        None,
        Some(ritornel_source::Span {
            from_ms: start + 1000,
            to_ms: now,
        }),
        Some(ritornel_source::Span {
            from_ms: start - 14 * 24 * HOUR,
            to_ms: start,
        }),
    ] {
        let revision = at.library.meta().unwrap().revision;
        assert_eq!(
            at.library
                .history()
                .recheck_unknown_deliveries(account, read, Some(0), None)
                .unwrap(),
            0
        );
        assert_eq!(at.library.meta().unwrap().revision, revision);
    }
    assert_eq!(recheck_now(&at, account, None), 0);
    // Nor one played before scrobbling was turned on.
    assert_eq!(recheck_now(&at, account, Some(start + 1)), 0);
    assert!(due_seconds(&at, account).is_empty());

    assert_eq!(recheck_now(&at, account, Some(0)), 1);
    assert_eq!(unknown_lost(&at), 0, "it waits to be sent");
    // The next import changes nothing while it waits.
    let revision = at.library.meta().unwrap().revision;
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    assert_eq!(at.library.meta().unwrap().revision, revision);

    // Told to try later, it goes on waiting as it was.
    let due = at
        .library
        .history()
        .take_due_deliveries(account, 0, 50)
        .unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].timestamp_s, start / 1000);
    at.library
        .history()
        .settle_deliveries(vec![(
            due[0].delivery,
            Settled::Later {
                detail: "offline".to_owned(),
                at_ms: now + 5 * MINUTE,
            },
        )])
        .unwrap();
    assert_eq!(
        at.library.history().delivery_counts(account).unwrap(),
        [("unknown".to_owned(), 1)]
    );
    assert!(due_seconds(&at, account).is_empty());
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    assert!(due_seconds(&at, account).is_empty());
    at.clock.set(now + 5 * MINUTE);

    let due = at
        .library
        .history()
        .take_due_deliveries(account, 0, 50)
        .unwrap();
    assert_eq!(due.len(), 1);
    at.library
        .history()
        .settle_deliveries(vec![(
            due[0].delivery,
            Settled::Accepted {
                artist: due[0].artist.clone(),
                title: due[0].title.clone(),
            },
        )])
        .unwrap();
    scrobble_of(
        &at,
        account,
        due[0].timestamp_s,
        &due[0].artist,
        &due[0].title,
    );
    assert_eq!(at.count("SELECT count(*) FROM play_event"), 1);
    at.clock.set(now + 12 * HOUR);
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    assert!(due_seconds(&at, account).is_empty());
}

#[test]
fn a_scrobble_never_answered_whose_echo_comes_back_is_accepted_and_never_sent_again() {
    let (at, account, start) = unanswered(&[0]);
    at.clock.set(start + 8 * HOUR);
    // It was to be sent again, and its echo came back first.
    assert_eq!(recheck_now(&at, account, Some(0)), 1);
    scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kites");
    assert_eq!(
        at.count("SELECT count(*) FROM play_event"),
        1,
        "the echo joins its play while it waits"
    );
    assert!(due_seconds(&at, account).is_empty());
    // Whether or not scrobbling is on.
    assert_eq!(recheck_now(&at, account, None), 0);
    assert_eq!(
        at.library.history().delivery_counts(account).unwrap(),
        [("accepted".to_owned(), 1)]
    );
    assert_eq!(unknown_lost(&at), 0);
    let incremental = derived_history(&at.library.history()).unwrap();
    at.rebuild(PlayRule::CURRENT, false);
    assert_eq!(derived_history(&at.library.history()).unwrap(), incremental);
}

#[test]
fn one_echo_stands_for_one_scrobble_never_answered() {
    // Two plays of one track in one second, as from two players: the
    // service took one.
    let (at, account, start) = unanswered(&[0, 0]);
    at.clock.set(start + 8 * HOUR);
    scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kites");
    assert_eq!(recheck_now(&at, account, Some(0)), 1);
    assert_eq!(
        at.library.history().delivery_counts(account).unwrap(),
        [("accepted".to_owned(), 1), ("unknown".to_owned(), 1)]
    );
    assert_eq!(due_seconds(&at, account), [start / 1000]);
    assert!(due_seconds(&at, account).is_empty());
}

#[test]
fn a_scrobble_never_answered_that_an_import_may_be_is_not_sent_again() {
    let (at, account, start) = unanswered(&[0, 600, 1200, 1800]);
    let second = start / 1000;
    at.clock.set(start + 8 * HOUR);
    // Its own second holds a scrobble under names that may be corrected.
    scrobble_keyed(&at, account, b"a", second, "Moss Arcade", "Paper Kite");
    // Its own second holds another track's scrobble.
    scrobble_keyed(
        &at,
        account,
        b"b",
        second + 600,
        "Someone Else",
        "Elsewhere",
    );
    // Its track is scrobbled a second away.
    scrobble_keyed(
        &at,
        account,
        b"c",
        second + 1201,
        "Moss Arcade",
        "Paper Kites",
    );
    // Nothing is near the last.
    assert_eq!(recheck_now(&at, account, Some(0)), 1);
    assert_eq!(unknown_lost(&at), 3);
    assert_eq!(due_seconds(&at, account), [second + 1800]);
}

#[test]
fn a_scrobble_to_be_sent_again_stays_unknown_when_it_may_no_longer_be_sent() {
    let (at, account, start) = unanswered(&[0, 600]);
    at.clock.set(start + 8 * HOUR);
    assert_eq!(recheck_now(&at, account, Some(0)), 2);
    // A scrobble that may be the first arrives before its turn, and the
    // second is excluded.
    scrobble_keyed(
        &at,
        account,
        b"a",
        start / 1000,
        "Moss Arcade",
        "Paper Kite",
    );
    exclude_listen(&at, Id::from_bytes([2; 16]));
    assert!(due_seconds(&at, account).is_empty());
    assert_eq!(
        at.library.history().delivery_counts(account).unwrap(),
        [("unknown".to_owned(), 2)]
    );
    assert_eq!(unknown_lost(&at), 2);
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
}

#[test]
fn a_scrobble_never_answered_is_not_sent_again_past_the_window_or_while_held() {
    let (at, account, start) = unanswered(&[0]);
    at.library
        .write(
            WriteRequest {
                method: "test.restore",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                ritornel_history::hold_sending(write.connection(), start + 2 * HOUR)?;
                Ok(String::new())
            },
        )
        .unwrap();
    at.clock.set(start + 8 * HOUR);
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    assert!(
        at.library
            .history()
            .release_hold(account, FULL_READ)
            .unwrap()
    );
    // The server restored from may have sent it until it went.
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    at.clock.set(start + 9 * HOUR - 1);
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    at.clock.set(start + 9 * HOUR);
    assert_eq!(recheck_now(&at, account, Some(0)), 1);
    // Its turn comes after the service takes it no longer.
    at.clock.set(start + crate::SEND_WITHIN_MS + 1);
    assert!(due_seconds(&at, account).is_empty());
    assert_eq!(unknown_lost(&at), 1);
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
}

#[test]
fn a_run_that_ends_while_sending_again_waits_for_another_import() {
    let (at, account, start) = unanswered(&[0]);
    at.clock.set(start + 8 * HOUR);
    assert_eq!(recheck_now(&at, account, Some(0)), 1);
    assert_eq!(due_seconds(&at, account), [start / 1000]);
    assert_eq!(at.library.history().abandon_sending().unwrap(), 1);
    assert!(due_seconds(&at, account).is_empty());
    assert_eq!(recheck_now(&at, account, Some(0)), 0, "it began too soon");
    at.clock.set(start + 9 * HOUR);
    assert_eq!(recheck_now(&at, account, Some(0)), 1);
}

#[test]
fn an_unknown_delivery_with_a_time_to_try_again_is_not_sent_for_that() {
    use crate::Settled;

    let (at, account, start) = {
        let at = library();
        let account = at
            .library
            .history()
            .ensure_service_account("lastfm", "someone", None)
            .unwrap();
        let start = T0 + 10 * MINUTE;
        at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
        at.library.history().plan_deliveries(account, 0).unwrap();
        (at, account, start)
    };
    let due = at
        .library
        .history()
        .take_due_deliveries(account, 0, 50)
        .unwrap();
    at.library
        .history()
        .settle_deliveries(vec![(
            due[0].delivery,
            Settled::Later {
                detail: "offline".to_owned(),
                at_ms: start + HOUR,
            },
        )])
        .unwrap();
    at.clock.set(start + HOUR);
    assert_eq!(due_seconds(&at, account), [start / 1000]);
    assert_eq!(at.library.history().abandon_sending().unwrap(), 1);
    assert_eq!(
        at.count("SELECT count(*) FROM history_delivery WHERE next_attempt_at_ms IS NOT NULL"),
        1
    );
    at.clock.set(start + 2 * HOUR);
    assert!(due_seconds(&at, account).is_empty());
}

#[test]
fn a_scrobble_an_import_brings_back_is_no_answer_since_a_refusal() {
    use crate::Settled;

    let (at, account, start) = unanswered(&[0]);
    at.send(
        &at.listen(9, 1, start + 2 * HOUR, 250_000),
        PlayRule::CURRENT,
    );
    assert_eq!(at.library.history().plan_deliveries(account, 0).unwrap(), 1);
    let due = at
        .library
        .history()
        .take_due_deliveries(account, 0, 50)
        .unwrap();
    at.library
        .history()
        .settle_deliveries(vec![(
            due[0].delivery,
            Settled::Refused("Invalid API key".to_owned()),
        )])
        .unwrap();
    scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kites");
    at.clock.set(start + 8 * HOUR);
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    assert_eq!(
        at.library.history().delivery_counts(account).unwrap(),
        [("accepted".to_owned(), 1), ("refused".to_owned(), 1)]
    );
    let lost = at
        .library
        .history()
        .lost_scrobbles(i64::MIN, Some("someone"), true)
        .unwrap();
    assert_eq!(lost.refused.map(|failing| failing.count), Some(1));
}

/// Holds sending as a backup's copy of the library taken now is held.
fn hold(at: &Library, taken_at_ms: i64) {
    at.library
        .write(
            WriteRequest {
                method: "test.restore",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                ritornel_history::hold_sending(write.connection(), taken_at_ms)?;
                Ok(String::new())
            },
        )
        .unwrap();
}

#[test]
fn restored_deliveries_wait_for_plays_to_rebuild() {
    let at = library();
    let history = at.library.history();
    let account = history
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let start = (T0 + 10 * MINUTE) / 1000 * 1000;
    at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
    assert_eq!(history.plan_deliveries(account, start - MINUTE).unwrap(), 1);
    hold(&at, start);
    let pending = |on: bool| {
        at.library
            .write(
                WriteRequest {
                    method: "test.pending",
                    command: None,
                    client: None,
                }
                .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
                move |write| {
                    write
                        .connection()
                        .execute("UPDATE library_meta SET history_rebuild_pending = ?1", [on])?;
                    Ok(String::new())
                },
            )
            .unwrap();
    };
    let ingest = |record: &ListenRecord| {
        let sent_at = record.ended_at_ms + MINUTE;
        at.clock.set(sent_at);
        let stamps = SendStamps {
            sent_at_ms: sent_at,
            sent_mono_ms: record.started_mono_ms + (sent_at - record.started_at_ms),
            sent_boot: BOOT,
        };
        ingest_listen_by(&history, record, stamps, PlayRule::CURRENT)
    };
    pending(true);
    let now = crate::Clock::now_ms(&*at.clock);
    let rechecked = history.recheck_unknown_deliveries(account, fortnight(now), Some(0), None);
    assert!(
        matches!(rechecked, Err(Error::HistoryRebuilding)),
        "{rechecked:?}"
    );
    let released = history.release_hold(account, FULL_READ);
    assert!(
        matches!(released, Err(Error::HistoryRebuilding)),
        "{released:?}"
    );
    assert!(history.held_for_import(account).unwrap().is_some());
    // With no window after a restore to reconcile in, a listen is taken.
    ingest(&at.listen(2, 1, start + 5 * MINUTE, 250_000)).unwrap();
    pending(false);
    assert!(history.release_hold(account, FULL_READ).unwrap());
    // Within that window, a late listen waits until plays are whole.
    pending(true);
    let late = ingest(&at.listen(3, 0, start + 10 * MINUTE, 200_000));
    assert!(matches!(late, Err(Error::HistoryRebuilding)), "{late:?}");
    pending(false);
    ingest(&at.listen(3, 0, start + 10 * MINUTE, 200_000)).unwrap();
}

#[test]
fn a_scrobble_to_be_sent_again_when_a_backup_was_taken_is_not_sent_by_the_library_restored() {
    let (at, account, start) = unanswered(&[0]);
    at.clock.set(start + 8 * HOUR);
    assert_eq!(recheck_now(&at, account, Some(0)), 1);
    hold(&at, start + 8 * HOUR);
    // The server it was taken from may send it now. The library restored
    // sends nothing while it is held, keeps surfacing it in lost_scrobbles
    // even with scrobbling on, and sends nothing once released.
    assert!(due_seconds(&at, account).is_empty());
    assert_eq!(unknown_lost(&at), 1);
    let released = start + 10 * HOUR;
    at.clock.set(released);
    assert!(
        at.library
            .history()
            .release_hold(account, FULL_READ)
            .unwrap()
    );
    assert!(due_seconds(&at, account).is_empty());
    assert_eq!(unknown_lost(&at), 1);
    // Whatever the import that released it showed, or if it showed
    // nothing, or if the next began too soon.
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    assert_eq!(
        at.library
            .history()
            .recheck_unknown_deliveries(account, None, Some(0), None)
            .unwrap(),
        0
    );
    at.clock.set(released + HOUR - 1);
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    assert!(due_seconds(&at, account).is_empty());
    // One that began an hour after shows that it was not sent.
    at.clock.set(released + HOUR);
    assert_eq!(recheck_now(&at, account, Some(0)), 1);
    assert_eq!(due_seconds(&at, account), [start / 1000]);
}

#[test]
fn a_scrobble_the_server_restored_from_sent_again_is_accepted_by_its_echo() {
    let (at, account, start) = unanswered(&[0]);
    at.clock.set(start + 8 * HOUR);
    assert_eq!(recheck_now(&at, account, Some(0)), 1);
    hold(&at, start + 8 * HOUR);
    scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kites");
    at.clock.set(start + 10 * HOUR);
    assert!(
        at.library
            .history()
            .release_hold(account, FULL_READ)
            .unwrap()
    );
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    assert_eq!(
        at.library.history().delivery_counts(account).unwrap(),
        [("accepted".to_owned(), 1)]
    );
    assert_eq!(at.count("SELECT count(*) FROM play_event"), 1);
}

#[test]
fn a_scrobble_to_be_sent_again_is_said_again_once_scrobbling_is_off() {
    let (at, account, start) = unanswered(&[0, 600]);
    at.clock.set(start + 8 * HOUR);
    assert_eq!(recheck_now(&at, account, Some(0)), 2);
    let lost = |signed_in: Option<&str>, scrobbling: bool| {
        at.library
            .history()
            .lost_scrobbles(i64::MIN, signed_in, scrobbling)
            .unwrap()
            .unknown
            .map_or(0, |failing| failing.count)
    };
    // It is left out only while it waits to be sent: not with scrobbling off,
    // signed out or signed in to another account.
    assert_eq!(lost(Some("someone"), true), 0);
    assert_eq!(lost(Some("someone"), false), 2);
    assert_eq!(lost(Some("another"), true), 2);
    assert_eq!(lost(None, false), 2);
    // An import with scrobbling off takes an echo first, and the mark off the
    // others: turned on again, nothing is sent for it.
    scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kites");
    assert_eq!(recheck_now(&at, account, None), 0);
    assert_eq!(
        at.library.history().delivery_counts(account).unwrap(),
        [("accepted".to_owned(), 1), ("unknown".to_owned(), 1)]
    );
    assert_eq!(lost(Some("someone"), true), 1);
    assert!(due_seconds(&at, account).is_empty());
    let revision = at.library.meta().unwrap().revision;
    assert_eq!(recheck_now(&at, account, None), 0);
    assert_eq!(at.library.meta().unwrap().revision, revision);
}

#[test]
fn a_play_begun_in_the_second_scrobbling_was_turned_on_is_sent_again_after_a_try() {
    use crate::Settled;

    let play = |ms: i64| {
        let at = library();
        let account = at
            .library
            .history()
            .ensure_service_account("lastfm", "someone", None)
            .unwrap();
        let start = T0 + 10 * MINUTE + ms;
        at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
        (at, account)
    };
    let from = T0 + 10 * MINUTE + 500;
    let take = |at: &Library, account| {
        at.library
            .history()
            .take_due_deliveries(account, from, 50)
            .unwrap()
    };
    let settle = |at: &Library, due: &[crate::Due], settled: Settled| {
        at.library
            .history()
            .settle_deliveries(vec![(due[0].delivery, settled)])
            .unwrap();
    };
    let later = || Settled::Later {
        detail: "offline".to_owned(),
        at_ms: T0,
    };
    let (at, account) = play(800);
    assert_eq!(
        at.library.history().plan_deliveries(account, from).unwrap(),
        1
    );
    let due = take(&at, account);
    assert_eq!(due[0].timestamp_s, (T0 + 10 * MINUTE) / 1000);
    // Tried, and tried again.
    settle(&at, &due, later());
    let due = take(&at, account);
    assert_eq!(due.len(), 1);
    // Unanswered, and sent again.
    settle(&at, &due, Settled::Unknown("no answer".to_owned()));
    at.clock.set(T0 + 8 * HOUR);
    assert_eq!(recheck_now(&at, account, Some(from)), 1);
    let due = take(&at, account);
    assert_eq!(due.len(), 1);
    settle(&at, &due, later());
    assert_eq!(take(&at, account).len(), 1);

    // One begun before it, in its second, is sent neither time.
    let (at, account) = play(200);
    assert_eq!(at.library.history().plan_deliveries(account, 0).unwrap(), 1);
    let due = at
        .library
        .history()
        .take_due_deliveries(account, 0, 50)
        .unwrap();
    settle(&at, &due, Settled::Unknown("no answer".to_owned()));
    at.clock.set(T0 + 8 * HOUR);
    assert_eq!(recheck_now(&at, account, Some(from)), 0);
    let (at, account) = play(200);
    assert_eq!(at.library.history().plan_deliveries(account, 0).unwrap(), 1);
    let due = at
        .library
        .history()
        .take_due_deliveries(account, 0, 50)
        .unwrap();
    settle(&at, &due, later());
    assert!(take(&at, account).is_empty());
    assert_eq!(
        at.library.history().delivery_counts(account).unwrap(),
        [("withdrawn".to_owned(), 1)]
    );
}

#[test]
fn excluded_pending_play_leaves_the_import_for_the_next_delivery() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = T0 + 10 * MINUTE;
    let excluded = at.listen(1, 0, start, 200_000);
    at.send(&excluded, PlayRule::CURRENT);
    at.send(&at.listen(2, 0, start + 2_000, 200_000), PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 2);
    exclude_listen(&at, excluded.observation_id.into());
    scrobble_of(&at, account, start / 1000 + 1, "Moss Arcade", "Paper Kites");
    assert!(h.take_due_deliveries(account, 0, 50).unwrap().is_empty());
    let claims: i64 = at
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT count(*) FROM history_delivery
                 WHERE state = 'withdrawn' AND detail = ?1",
                [ritornel_history::test_helpers::ALREADY_SCROBBLED],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(claims, 1);
    let lost = h
        .lost_scrobbles(0, Some("someone"), true)
        .unwrap()
        .withdrawn
        .unwrap();
    assert_eq!(lost.count, 1);
    assert_eq!(lost.detail.as_deref(), Some("its play is excluded"));
}

#[test]
fn expiry_while_waiting_for_the_writer_prevents_a_claim() {
    for queued in [false, true] {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let start = T0 + 10 * MINUTE;
        at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
        if queued {
            assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
        }
        scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kites");
        at.clock.set(start + crate::SEND_WITHIN_MS);
        at.clock
            .writer_lag_ms
            .store(1, std::sync::atomic::Ordering::SeqCst);
        if queued {
            assert!(h.take_due_deliveries(account, 0, 50).unwrap().is_empty());
            assert_eq!(
                h.delivery_counts(account).unwrap(),
                [("withdrawn".to_owned(), 1)]
            );
            let lost = h
                .lost_scrobbles(0, Some("someone"), true)
                .unwrap()
                .withdrawn
                .unwrap();
            assert_eq!(lost.count, 1);
            assert_eq!(
                lost.detail.as_deref(),
                Some("its play is too old for Last.fm to take")
            );
        } else {
            assert_eq!(h.plan_deliveries(account, 0).unwrap(), 0);
            assert!(h.delivery_counts(account).unwrap().is_empty());
        }
    }
}

#[test]
fn late_predecessor_keeps_already_scrobbled_continuation_covered_in_both_orders() {
    // Arrival order 1 (#790): continuation + matching scrobble arrive and are
    // planned first, then the 400 ms crash predecessor arrives 1 second earlier.
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = (T0 + 10 * MINUTE) / 1000 * 1000;

    let mut previous = at.listen(1, 0, start, 400);
    previous.end_reason = "crash".to_owned();
    let mut resumed = at.listen(2, 0, start + 1_000, 200_000);
    resumed.start_reason = "resume".to_owned();
    resumed.continues_observation_id = Some(previous.observation_id);
    resumed.start_position_ms = 400;

    at.send(&resumed, PlayRule::CURRENT);
    scrobble_of(&at, account, start / 1000 + 1, "Moss Arcade", "Paper Kites");
    assert_eq!(h.plan_deliveries(account, start - MINUTE).unwrap(), 0);
    let paired_before: (Option<i64>, Option<String>, Option<i64>) = at
        .library
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT scrobble_observation_id, reason_code, send_revision
                 FROM history_delivery",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?)
        })
        .unwrap();
    assert!(paired_before.0.is_some());
    assert_eq!(paired_before.1.as_deref(), Some("already_scrobbled"));
    assert_eq!(paired_before.2, None);

    // Late predecessor shifts the play's primary observation: still 1 local play,
    // still covered, zero due deliveries, zero lost scrobbles.
    at.send(&previous, PlayRule::CURRENT);
    assert_eq!(
        at.count("SELECT count(*) FROM play_event WHERE is_ours = 1"),
        1
    );
    assert_eq!(h.plan_deliveries(account, start - MINUTE).unwrap(), 0);
    assert!(h.take_due_deliveries(account, 0, 50).unwrap().is_empty());
    assert_eq!(
        h.lost_scrobbles(0, Some("someone"), true).unwrap(),
        crate::LostScrobbles::default()
    );

    // A genuinely separate play of the same track is still planned and sent.
    let separate = at.listen(3, 0, start + 1_000, 200_000);
    at.send(&separate, PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, start - MINUTE).unwrap(), 1);
    assert_eq!(h.take_due_deliveries(account, 0, 50).unwrap().len(), 1);
    assert_eq!(at.rebuild(PlayRule::CURRENT, true).changed, 0);

    // Arrival order 2: predecessor first, then continuation + scrobble.
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let mut previous = at.listen(1, 0, start, 400);
    previous.end_reason = "crash".to_owned();
    let mut resumed = at.listen(2, 0, start + 1_000, 200_000);
    resumed.start_reason = "resume".to_owned();
    resumed.continues_observation_id = Some(previous.observation_id);
    resumed.start_position_ms = 400;

    at.send(&previous, PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, start - MINUTE).unwrap(), 0);
    at.send(&resumed, PlayRule::CURRENT);
    scrobble_of(&at, account, start / 1000 + 1, "Moss Arcade", "Paper Kites");
    assert_eq!(h.plan_deliveries(account, start - MINUTE).unwrap(), 0);
    assert!(h.take_due_deliveries(account, 0, 50).unwrap().is_empty());
    let separate = at.listen(3, 0, start + 1_000, 200_000);
    at.send(&separate, PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, start - MINUTE).unwrap(), 1);
    assert_eq!(h.take_due_deliveries(account, 0, 50).unwrap().len(), 1);
    assert_eq!(at.rebuild(PlayRule::CURRENT, true).changed, 0);
}

#[test]
fn restore_and_late_listens_never_reuse_import_paired_to_withdrawal() {
    // Part A (#811): two listens 300 ms apart, one external scrobble leaves
    // one paired withdrawal and one pending delivery. After restore + release,
    // the pending delivery must stay pending without a distinct second import.
    for with_second_import in [false, true] {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let start_s = (T0 + 10 * MINUTE) / 1000;
        let start = start_s * 1000;

        at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
        at.send(&at.listen(2, 0, start + 300, 200_000), PlayRule::CURRENT);
        scrobble_keyed(
            &at,
            account,
            b"ext-1",
            start_s,
            "Moss Arcade",
            "Paper Kites",
        );
        assert_eq!(h.plan_deliveries(account, start - MINUTE).unwrap(), 1);
        assert_eq!(
            h.delivery_counts(account).unwrap(),
            [("pending".to_owned(), 1), ("withdrawn".to_owned(), 1)]
        );

        hold(&at, start + MINUTE);
        // Re-importing the same scrobble is a no-op; optionally add a distinct
        // second scrobble from a send that succeeded after the backup.
        scrobble_keyed(
            &at,
            account,
            b"ext-1",
            start_s,
            "Moss Arcade",
            "Paper Kites",
        );
        if with_second_import {
            scrobble_keyed(
                &at,
                account,
                b"sent-2",
                start_s,
                "Moss Arcade",
                "Paper Kites",
            );
        }
        assert!(h.release_hold(account, FULL_READ).unwrap());
        if with_second_import {
            assert_eq!(
                h.delivery_counts(account).unwrap(),
                [("accepted".to_owned(), 1), ("withdrawn".to_owned(), 1)]
            );
            assert!(h.take_due_deliveries(account, 0, 50).unwrap().is_empty());
            assert_eq!(
                at.count(
                    "SELECT count(DISTINCT scrobble_observation_id) FROM history_delivery
                     WHERE scrobble_observation_id IS NOT NULL"
                ),
                2
            );
        } else {
            assert_eq!(
                h.delivery_counts(account).unwrap(),
                [("pending".to_owned(), 1), ("withdrawn".to_owned(), 1)]
            );
            assert_eq!(h.take_due_deliveries(account, 0, 50).unwrap().len(), 1);
        }
        assert_eq!(at.rebuild(PlayRule::CURRENT, true).changed, 0);
    }

    // Part B (#811 late-listen path): second listen arrives after release_hold.
    for with_second_import in [false, true] {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let start_s = (T0 + 10 * MINUTE) / 1000;
        let start = start_s * 1000;

        at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
        scrobble_keyed(
            &at,
            account,
            b"ext-1",
            start_s,
            "Moss Arcade",
            "Paper Kites",
        );
        assert_eq!(h.plan_deliveries(account, start - MINUTE).unwrap(), 0);
        hold(&at, start + MINUTE);
        if with_second_import {
            scrobble_keyed(
                &at,
                account,
                b"sent-2",
                start_s,
                "Moss Arcade",
                "Paper Kites",
            );
        }
        at.clock.set(start + 2 * MINUTE);
        assert!(h.release_hold(account, FULL_READ).unwrap());

        // Second listen arrives late inside the post-restore window.
        let late = at.listen(2, 0, start + 300, 200_000);
        ingest_listen_by(
            &h,
            &late,
            SendStamps {
                sent_at_ms: start + 2 * MINUTE,
                sent_mono_ms: late.started_mono_ms + (start + 2 * MINUTE - (start + 300)),
                sent_boot: BOOT,
            },
            PlayRule::CURRENT,
        )
        .unwrap();
        if with_second_import {
            assert_eq!(
                h.delivery_counts(account).unwrap(),
                [("accepted".to_owned(), 1), ("withdrawn".to_owned(), 1)]
            );
            assert_eq!(h.plan_deliveries(account, start - MINUTE).unwrap(), 0);
        } else {
            assert_eq!(
                h.delivery_counts(account).unwrap(),
                [("withdrawn".to_owned(), 1)]
            );
            assert_eq!(h.plan_deliveries(account, start - MINUTE).unwrap(), 1);
            assert_eq!(h.take_due_deliveries(account, 0, 50).unwrap().len(), 1);
        }
        assert_eq!(at.rebuild(PlayRule::CURRENT, true).changed, 0);
    }
}

#[test]
fn withdrawal_import_does_not_confirm_unknown_delivery_until_distinct_echo_arrives() {
    use crate::Settled;

    // #208 regression: queue two plays 300 ms apart, import one scrobble before
    // taking the batch. One withdraws (paired), the other goes out and ends
    // unknown. Recheck must keep it unknown until a distinct second scrobble
    // arrives.
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start_s = (T0 + 10 * MINUTE) / 1000;
    let start = start_s * 1000;

    at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
    at.send(&at.listen(2, 0, start + 300, 200_000), PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 2);

    scrobble_keyed(
        &at,
        account,
        b"ext-1",
        start_s,
        "Moss Arcade",
        "Paper Kites",
    );
    let due = h.take_due_deliveries(account, 0, 50).unwrap();
    assert_eq!(due.len(), 1);
    let send_rev = at.library.meta().unwrap().revision;
    h.settle_deliveries(vec![(
        due[0].delivery,
        Settled::Unknown("timed out".to_owned()),
    )])
    .unwrap();

    // Verify send_revision was stamped at dispatch and preserved through settle.
    let stored_send_rev: Option<i64> = at
        .library
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT send_revision FROM history_delivery WHERE id = ?1",
                [due[0].delivery],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(stored_send_rev, Some(send_rev));

    // Recheck without a second import: must remain unknown, not accepted, not
    // resent, and still visible in lost_scrobbles.
    at.clock.set(start + 8 * HOUR);
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    assert_eq!(
        h.delivery_counts(account).unwrap(),
        [("unknown".to_owned(), 1), ("withdrawn".to_owned(), 1)]
    );
    assert!(due_seconds(&at, account).is_empty());
    assert_eq!(unknown_lost(&at), 1);

    // Once a distinct second scrobble arrives, recheck confirms the unknown
    // delivery and pairs it to the second import.
    scrobble_keyed(
        &at,
        account,
        b"echo-2",
        start_s,
        "Moss Arcade",
        "Paper Kites",
    );
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    assert_eq!(
        h.delivery_counts(account).unwrap(),
        [("accepted".to_owned(), 1), ("withdrawn".to_owned(), 1)]
    );
    assert_eq!(unknown_lost(&at), 0);
    assert_eq!(
        at.count(
            "SELECT count(DISTINCT scrobble_observation_id) FROM history_delivery
             WHERE scrobble_observation_id IS NOT NULL"
        ),
        2
    );
    assert_eq!(at.rebuild(PlayRule::CURRENT, true).changed, 0);
}

#[test]
fn lost_scrobbles_suppresses_superseded_sibling_without_hiding_newer_loss() {
    use crate::Settled;

    // 1. Superseded withdrawal on resumed listen is hidden once predecessor is
    //    accepted (even before an echo arrives).
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = T0 + 10 * MINUTE;
    let (previous, resumed) = continued_listens(&at, start, false);
    at.send(&resumed, PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, start - MINUTE).unwrap(), 1);
    at.send(&previous, PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, start - MINUTE).unwrap(), 1);
    let due = h.take_due_deliveries(account, 0, 50).unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(
        h.lost_scrobbles(0, Some("someone"), true).unwrap(),
        crate::LostScrobbles::default(),
        "superseded withdrawal stays quiet while predecessor is sending"
    );
    h.settle_deliveries(vec![(
        due[0].delivery,
        Settled::Accepted {
            artist: due[0].artist.clone(),
            title: due[0].title.clone(),
        },
    )])
    .unwrap();
    assert_eq!(
        h.lost_scrobbles(0, Some("someone"), true).unwrap(),
        crate::LostScrobbles::default(),
        "superseded withdrawal stays quiet once predecessor is accepted"
    );

    // 2. Older dismissed loss on one observation must NOT hide a newer
    //    undismissed loss on another observation of the same play.
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let (previous, resumed) = continued_listens(&at, start, false);
    at.send(&resumed, PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, start - MINUTE).unwrap(), 1);
    // Withdraw resumed as ineligible (before scrobbling was turned on), then
    // dismiss at that revision.
    assert!(
        h.take_due_deliveries(account, start + 10 * MINUTE, 50)
            .unwrap()
            .is_empty()
    );
    let dismissed_rev = at.library.meta().unwrap().revision;
    assert_eq!(
        h.lost_scrobbles(0, Some("someone"), true)
            .unwrap()
            .withdrawn
            .map(|f| f.count),
        Some(1)
    );
    assert_eq!(
        h.lost_scrobbles(dismissed_rev, Some("someone"), true)
            .unwrap(),
        crate::LostScrobbles::default()
    );
    // Predecessor arrives later, is planned, then excluded and withdrawn.
    at.send(&previous, PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, start - MINUTE).unwrap(), 1);
    exclude_listen(&at, previous.observation_id.into());
    assert!(h.take_due_deliveries(account, 0, 50).unwrap().is_empty());
    let after_new_loss = h
        .lost_scrobbles(dismissed_rev, Some("someone"), true)
        .unwrap()
        .withdrawn
        .expect("newer loss on predecessor must remain visible after earlier dismissal");
    assert_eq!(after_new_loss.count, 1);
    assert_eq!(
        after_new_loss.detail.as_deref(),
        Some("its play is excluded")
    );
}

#[test]
fn send_revision_tracks_dispatch_and_resend_and_leaves_unsent_null() {
    use crate::Settled;

    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = (T0 + 10 * MINUTE) / 1000 * 1000;
    at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
    let read_state = |delivery: i64| -> (String, Option<String>, Option<i64>) {
        at.library
            .read(|conn| {
                Ok(conn.query_row(
                    "SELECT state, reason_code, send_revision
                     FROM history_delivery WHERE id = ?1",
                    [delivery],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?)
            })
            .unwrap()
    };
    let delivery_id: i64 = at.count("SELECT id FROM history_delivery");
    assert_eq!(read_state(delivery_id), ("pending".to_owned(), None, None));

    let due = h.take_due_deliveries(account, 0, 50).unwrap();
    let rev1 = at.library.meta().unwrap().revision;
    assert_eq!(
        read_state(due[0].delivery),
        ("sending".to_owned(), None, Some(rev1))
    );
    h.settle_deliveries(vec![(
        due[0].delivery,
        Settled::Unknown("timeout".to_owned()),
    )])
    .unwrap();
    assert_eq!(
        read_state(due[0].delivery),
        (
            "unknown".to_owned(),
            Some("unanswered".to_owned()),
            Some(rev1)
        )
    );

    at.clock.set(start + 8 * HOUR);
    assert_eq!(recheck_now(&at, account, Some(0)), 1);
    assert_eq!(
        read_state(due[0].delivery),
        (
            "unknown".to_owned(),
            Some("send_again".to_owned()),
            Some(rev1)
        )
    );
    let retry = h.take_due_deliveries(account, 0, 50).unwrap();
    let rev2 = at.library.meta().unwrap().revision;
    assert!(rev2 > rev1);
    assert_eq!(
        read_state(retry[0].delivery),
        (
            "sending".to_owned(),
            Some("send_again".to_owned()),
            Some(rev2)
        )
    );
    h.settle_deliveries(vec![(
        retry[0].delivery,
        Settled::Accepted {
            artist: retry[0].artist.clone(),
            title: retry[0].title.clone(),
        },
    )])
    .unwrap();
    assert_eq!(
        read_state(retry[0].delivery),
        (
            "accepted".to_owned(),
            Some("service_accepted".to_owned()),
            Some(rev2)
        )
    );
}

#[test]
fn pre_release_continuation_restore_reconciles_without_requeueing() {
    // A pending delivery on a resumed listen was backed up, sent before a
    // restore (so its echo is on Last.fm), and its earlier predecessor arrives
    // before `release_hold` runs. `release_hold` must still pair the waiting
    // row with the imported echo and leave nothing new to send.
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start_s = (T0 + 10 * MINUTE) / 1000;
    let start = start_s * 1000;
    let (previous, resumed) = continued_listens(&at, start, false);

    at.send(&resumed, PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, start - MINUTE).unwrap(), 1);
    hold(&at, start + MINUTE);

    // Predecessor arrives before release_hold, shifting the play's primary to
    // `previous` while `resumed` becomes a non-primary continuation row.
    at.send(&previous, PlayRule::CURRENT);
    scrobble_keyed(
        &at,
        account,
        b"pre-restore-echo",
        resumed.started_at_ms / 1000,
        "Moss Arcade",
        "Paper Kites",
    );

    at.clock.set(start + 2 * MINUTE);
    assert!(h.release_hold(account, FULL_READ).unwrap());
    assert_eq!(
        h.delivery_counts(account).unwrap(),
        [("accepted".to_owned(), 1)]
    );
    assert_eq!(h.plan_deliveries(account, start - MINUTE).unwrap(), 0);
}

#[test]
fn pre_release_continuation_restore_reconciles_service_corrected_title_at_predecessor() {
    // Regression: when a resumed listen has a pending delivery and its earlier
    // predecessor arrives before `release_hold`, a service-corrected echo at
    // the predecessor's second must still match (whether or not `plan_deliveries`
    // ran during the hold) and not be sent again.
    for plan_during_hold in [false, true] {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let start_s = (T0 + 10 * MINUTE) / 1000;
        let start = start_s * 1000;
        let (previous, resumed) = continued_listens(&at, start, false);

        at.send(&resumed, PlayRule::CURRENT);
        assert_eq!(h.plan_deliveries(account, start - MINUTE).unwrap(), 1);
        hold(&at, start + MINUTE);

        at.send(&previous, PlayRule::CURRENT);
        if plan_during_hold {
            assert_eq!(h.plan_deliveries(account, start - MINUTE).unwrap(), 1);
        }
        scrobble_keyed(
            &at,
            account,
            b"pre-restore-corrected",
            previous.started_at_ms / 1000,
            "Moss Arcade",
            "Paper Kites (Remastered)",
        );

        at.clock.set(start + 2 * MINUTE);
        assert!(h.release_hold(account, FULL_READ).unwrap());
        assert_eq!(
            h.plan_deliveries(account, start - MINUTE).unwrap(),
            0,
            "plan_during_hold={plan_during_hold}: predecessor must not be queued"
        );
        assert!(
            h.take_due_deliveries(account, start - MINUTE, 50)
                .unwrap()
                .is_empty(),
            "plan_during_hold={plan_during_hold}: must not resend corrected echo"
        );
        assert_eq!(
            h.delivery_counts(account).unwrap(),
            [("accepted".to_owned(), 1), ("withdrawn".to_owned(), 1)],
            "plan_during_hold={plan_during_hold}"
        );
        assert_eq!(
            h.lost_scrobbles(0, Some("someone"), true).unwrap(),
            crate::LostScrobbles::default(),
            "plan_during_hold={plan_during_hold}: superseded withdrawal stays quiet"
        );
    }
}

#[test]
fn restored_play_with_two_waiting_deliveries_takes_one_import() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = (T0 + 10 * MINUTE) / 1000 * 1000;
    let (previous, resumed) = continued_listens(&at, start, false);
    at.send(&resumed, PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
    hold(&at, start + MINUTE);
    at.send(&previous, PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
    for (key, listen) in [(&b"previous"[..], &previous), (b"resumed", &resumed)] {
        let second = listen.started_at_ms / 1000;
        scrobble_keyed(&at, account, key, second, "Moss Arcade", "Lanternfish");
    }
    assert!(h.release_hold(account, FULL_READ).unwrap());
    assert_eq!(
        h.delivery_counts(account).unwrap(),
        [("accepted".to_owned(), 1), ("pending".to_owned(), 1)]
    );
    assert!(h.take_due_deliveries(account, 0, 50).unwrap().is_empty());
}

#[test]
fn restored_wall_clock_listen_takes_closest_import_of_its_track() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = (T0 + 10 * MINUTE) / 1000 * 1000;
    let listen = at.listen(1, 0, start, 200_000);
    at.clock.set(start + 5 * MINUTE);
    // Sent after a reboot, so it is dated by the sender's wall clock.
    let stamps = SendStamps {
        sent_at_ms: start + 5 * MINUTE,
        sent_mono_ms: 10_000,
        sent_boot: Id::from_bytes([0xde; 16]),
    };
    ingest_listen_by(&h, &listen, stamps, PlayRule::CURRENT).unwrap();
    hold(&at, start + 5 * MINUTE);
    for (key, off, title) in [
        (&b"far"[..], 4, "Paper Kites"),
        (b"near", -2, "Paper Kites"),
        (b"other", 1, "Lanternfish"),
    ] {
        let second = start / 1000 + off;
        scrobble_keyed(&at, account, key, second, "Moss Arcade", title);
    }
    assert!(h.release_hold(account, FULL_READ).unwrap());
    assert_eq!(
        at.count("SELECT sent_at_s FROM history_delivery WHERE state = 'accepted'"),
        start / 1000 - 2
    );
}

#[test]
fn restored_same_second_same_artist_plays_do_not_let_first_steal_seconds_scrobble() {
    for planned in [true, false] {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let start = (T0 + 10 * MINUTE) / 1000 * 1000;

        // Two counted, non-excluded plays of the same artist in one exact second:
        // play 1 is "Paper Kites" (track 0) and play 2 is "Lanternfish" (track 1).
        let first = at.listen(0xa1, 0, start, 200_000);
        let second = at.listen(0xa2, 1, start + 250, 200_000);
        at.send(&first, PlayRule::CURRENT);
        at.send(&second, PlayRule::CURRENT);
        if planned {
            assert_eq!(h.plan_deliveries(account, start - MINUTE).unwrap(), 2);
        }
        hold(&at, start + MINUTE);

        // Only the second play was scrobbled before the restore.
        scrobble_keyed(
            &at,
            account,
            b"second-play-echo",
            start / 1000,
            "Moss Arcade",
            "Lanternfish",
        );

        assert!(h.release_hold(account, FULL_READ).unwrap());
        // The second play takes its exact-track echo; the first stays unmatched
        // instead of stealing it via `corrected_track` on the shared artist.
        assert_eq!(
            at.count("SELECT count(*) FROM play_event WHERE counts = 1"),
            2,
            "planned={planned}"
        );
        let rows: Vec<(String, String, Option<String>, Option<i64>)> = at
            .library
            .read(|connection| {
                let mut stmt = connection.prepare(
                    "SELECT title, state, reason_code, scrobble_observation_id
                     FROM history_delivery ORDER BY id",
                )?;
                let rows = stmt.query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })?;
                Ok(rows.collect::<rusqlite::Result<_>>()?)
            })
            .unwrap();
        if planned {
            assert_eq!(rows.len(), 2, "planned={planned}: {rows:?}");
            assert_eq!(rows[0].0, "Paper Kites");
            assert_eq!(rows[0].1, "pending");
            assert!(rows[0].3.is_none());
            assert_eq!(rows[1].0, "Lanternfish");
            assert_eq!(rows[1].1, "accepted");
            assert_eq!(rows[1].2.as_deref(), Some("restored"));
            assert!(rows[1].3.is_some());
        } else {
            assert_eq!(rows.len(), 1, "planned={planned}: {rows:?}");
            assert_eq!(rows[0].0, "Lanternfish");
            assert_eq!(rows[0].1, "accepted");
            assert_eq!(rows[0].2.as_deref(), Some("restored"));
            assert!(rows[0].3.is_some());
        }
        assert_eq!(at.rebuild(PlayRule::CURRENT, true).changed, 0);
    }
}

#[test]
fn post_release_continuation_restore_reconciles_service_corrected_title_at_predecessor() {
    // When a resumed listen has a `pending` delivery, `release_hold` runs
    // first, and the earlier predecessor arrives late inside the post-restore
    // window, `reconcile_late_listens` must reconcile the predecessor against a
    // service-corrected echo rather than letting the pending sibling block it.
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start_s = (T0 + 10 * MINUTE) / 1000;
    let start = start_s * 1000;
    let (previous, resumed) = continued_listens(&at, start, false);

    at.send(&resumed, PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, start - MINUTE).unwrap(), 1);
    hold(&at, start + MINUTE);

    scrobble_keyed(
        &at,
        account,
        b"post-release-corrected",
        previous.started_at_ms / 1000,
        "Moss Arcade",
        "Paper Kites (Remastered)",
    );

    at.clock.set(start + 2 * MINUTE);
    assert!(h.release_hold(account, FULL_READ).unwrap());
    assert_eq!(
        h.delivery_counts(account).unwrap(),
        [("pending".to_owned(), 1)]
    );

    // Predecessor arrives after `release_hold` inside the post-restore window.
    at.send(&previous, PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, start - MINUTE).unwrap(), 0);
    assert!(
        h.take_due_deliveries(account, start - MINUTE, 50)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        h.delivery_counts(account).unwrap(),
        [("accepted".to_owned(), 1), ("withdrawn".to_owned(), 1)]
    );
    assert_eq!(
        h.lost_scrobbles(0, Some("someone"), true).unwrap(),
        crate::LostScrobbles::default()
    );
    assert_eq!(at.rebuild(PlayRule::CURRENT, true).changed, 0);
}

#[test]
fn release_hold_requires_read_span_to_cover_backup_and_unsent_plays() {
    use ritornel_source::Span;

    // 1. Empty library: degenerate span, lagging to_ms, and too-recent from_ms
    // all keep the hold without taking a library revision.
    {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let backup_s = (T0 + HOUR) / 1000;
        let backup_ms = backup_s * 1000;
        hold(&at, backup_ms);
        at.clock.set(backup_ms + MINUTE);
        let rev = at.library.meta().unwrap().revision;

        for bad in [
            Span {
                from_ms: backup_ms,
                to_ms: backup_ms,
            },
            Span {
                from_ms: 0,
                to_ms: backup_ms,
            },
            Span {
                from_ms: backup_ms - HOUR,
                to_ms: backup_ms + MINUTE,
            },
        ] {
            assert!(!h.release_hold(account, bad).unwrap(), "{bad:?}");
            assert!(h.held_for_import(account).unwrap().is_some(), "{bad:?}");
            assert_eq!(at.library.meta().unwrap().revision, rev, "{bad:?}");
        }
        assert!(
            h.release_hold(
                account,
                Span {
                    from_ms: 0,
                    to_ms: (backup_s + 1) * 1000,
                },
            )
            .unwrap()
        );
        assert!(h.held_for_import(account).unwrap().is_none());
    }

    // 2. Unplanned listen after backup: read must strictly exceed the play's second.
    {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let backup_s = (T0 + HOUR) / 1000;
        let play_s = backup_s + 60;
        let play_ms = play_s * 1000;
        at.clock.set(play_ms + MINUTE);
        let rec = at.listen(0x91, 0, play_ms, 120_000);
        at.send(&rec, PlayRule::CURRENT);
        hold(&at, backup_s * 1000);
        scrobble_keyed(
            &at,
            account,
            b"window-unplanned",
            play_s,
            "Moss Arcade",
            "Paper Kites",
        );

        let rev = at.library.meta().unwrap().revision;
        assert!(
            !h.release_hold(
                account,
                Span {
                    from_ms: 0,
                    to_ms: play_s * 1000,
                },
            )
            .unwrap()
        );
        assert!(h.held_for_import(account).unwrap().is_some());
        assert_eq!(at.library.meta().unwrap().revision, rev);

        assert!(
            h.release_hold(
                account,
                Span {
                    from_ms: 0,
                    to_ms: (play_s + 1) * 1000,
                },
            )
            .unwrap()
        );
        assert!(h.held_for_import(account).unwrap().is_none());
        assert_eq!(
            h.delivery_counts(account).unwrap(),
            [("accepted".to_owned(), 1)]
        );
    }

    // 3. `server_wall` unplanned listen requires coverage through `second + tolerance_s`.
    {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let play_s = (T0 + HOUR) / 1000;
        let play_ms = play_s * 1000;
        at.clock.set(play_ms + MINUTE);
        let rec = at.listen(0x92, 0, play_ms, 120_000);
        let other_boot = Id::from_bytes([0xee; 16]);
        at.library
            .history()
            .ingest(Observations::Listen {
                record: &rec,
                stamps: SendStamps {
                    sent_at_ms: play_ms + MINUTE,
                    sent_mono_ms: 0,
                    sent_boot: other_boot,
                },
            })
            .unwrap();
        assert_eq!(
            at.count("SELECT count(*) FROM play_event WHERE clock_basis = 'server_wall'"),
            1
        );
        hold(&at, (play_s - 60) * 1000);

        // `SERVER_WALL_PRECISION_MS` is 5s, so `second + 5` must be inside `[from, to)`.
        assert!(
            !h.release_hold(
                account,
                Span {
                    from_ms: 0,
                    to_ms: (play_s + 5) * 1000,
                },
            )
            .unwrap()
        );
        assert!(h.held_for_import(account).unwrap().is_some());

        assert!(
            h.release_hold(
                account,
                Span {
                    from_ms: 0,
                    to_ms: (play_s + 6) * 1000,
                },
            )
            .unwrap()
        );
        assert!(h.held_for_import(account).unwrap().is_none());
    }
}

#[test]
fn release_hold_checks_refreshed_pending_second_and_allows_expired_pending_rows() {
    use ritornel_source::Span;

    // 1. A refreshable (`attempts == 0`) pending delivery whose play moved later
    // requires `read` to cover both `sent_at_s` and the moved `event_at_ms`.
    {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let orig_s = (T0 + HOUR) / 1000;
        let moved_s = orig_s + 300;
        at.clock.set(moved_s * 1000 + MINUTE);
        let rec = at.listen(0x93, 0, moved_s * 1000, 120_000);
        at.send(&rec, PlayRule::CURRENT);
        assert_eq!(
            h.plan_deliveries(account, orig_s * 1000 - MINUTE).unwrap(),
            1
        );
        at.library
            .write(
                WriteRequest {
                    method: "test.shiftQueuedSecond",
                    command: None,
                    client: None,
                }
                .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
                move |write| {
                    write
                        .connection()
                        .execute("UPDATE history_delivery SET sent_at_s = ?1", [orig_s])?;
                    Ok(String::new())
                },
            )
            .unwrap();
        hold(&at, (orig_s + 60) * 1000);
        at.clock.set((moved_s + 60) * 1000);

        // Covers `orig_s` and `backup_s`, stops before `moved_s`.
        assert!(
            !h.release_hold(
                account,
                Span {
                    from_ms: 0,
                    to_ms: moved_s * 1000,
                },
            )
            .unwrap()
        );
        assert!(h.held_for_import(account).unwrap().is_some());

        assert!(
            h.release_hold(
                account,
                Span {
                    from_ms: 0,
                    to_ms: (moved_s + 1) * 1000,
                },
            )
            .unwrap()
        );
        assert!(h.held_for_import(account).unwrap().is_none());
    }

    // 2. A stale pending delivery already older than `SEND_WITHIN_MS` before
    // the backup does not wedge an incremental 14-day restore sync.
    {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let old_s = (T0 + HOUR) / 1000;
        let old_ms = old_s * 1000;
        at.clock.set(old_ms + MINUTE);
        let rec = at.listen(0x94, 0, old_ms, 120_000);
        at.send(&rec, PlayRule::CURRENT);
        assert_eq!(h.plan_deliveries(account, old_ms - MINUTE).unwrap(), 1);

        let day = 24 * HOUR;
        let backup_ms = old_ms + 20 * day;
        hold(&at, backup_ms);
        at.clock.set(backup_ms + HOUR);

        let incremental = Span {
            from_ms: backup_ms - 14 * day,
            to_ms: backup_ms + HOUR,
        };
        assert!(h.release_hold(account, incremental).unwrap());
        assert!(h.held_for_import(account).unwrap().is_none());
    }
}

#[test]
fn release_hold_exempts_post_restore_captures_but_covers_future_and_pre_backup_captures() {
    use ritornel_source::Span;

    // 1. Playing music on the restored hub while the first import runs does not
    // block hold release when the import already covered up through the backup.
    {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let backup_ms = T0 + HOUR;
        hold(&at, backup_ms);
        let opened_ms = backup_ms + HOUR;
        at.clock.set(opened_ms);
        assert!(h.opened_restored(Some(account)).unwrap().is_some());

        // Import starts at `opened_ms` (read ends at `opened_ms`). While it runs,
        // the listener plays a track at `opened_ms + 30s` and planning queues it.
        let play_ms = opened_ms + 30_000;
        at.clock.set(play_ms + MINUTE);
        let rec = at.listen(0x95, 0, play_ms, 120_000);
        at.send(&rec, PlayRule::CURRENT);
        assert_eq!(h.plan_deliveries(account, opened_ms).unwrap(), 1);

        // Import finishes at `opened_ms + 5m` with `read = [0, opened_ms)`.
        at.clock.set(opened_ms + 5 * MINUTE);
        assert!(
            h.release_hold(
                account,
                Span {
                    from_ms: 0,
                    to_ms: opened_ms,
                },
            )
            .unwrap()
        );
        assert!(h.held_for_import(account).unwrap().is_none());
        assert_eq!(
            h.delivery_counts(account).unwrap(),
            [("pending".to_owned(), 1)]
        );
    }

    // 2. A capture received after the restore opened but dated in the future
    // relative to `now_ms` (e.g. a satellite whose accurate clock is ahead of a
    // lagging hub) still requires coverage.
    {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let backup_ms = T0 + HOUR;
        hold(&at, backup_ms);
        let opened_ms = backup_ms + HOUR;
        at.clock.set(opened_ms);
        assert!(h.opened_restored(Some(account)).unwrap().is_some());

        let future_play_ms = opened_ms + 30 * MINUTE;
        at.clock.set(opened_ms + MINUTE);
        let rec = at.listen(0x98, 0, future_play_ms, 120_000);
        h.ingest(Observations::Listen {
            record: &rec,
            stamps: SendStamps {
                sent_at_ms: opened_ms + MINUTE,
                sent_mono_ms: 0,
                sent_boot: Id::from_bytes([0xef; 16]),
            },
        })
        .unwrap();

        // Hub clock is still at `opened_ms + 5m < future_play_ms`.
        at.clock.set(opened_ms + 5 * MINUTE);
        assert!(
            !h.release_hold(
                account,
                Span {
                    from_ms: 0,
                    to_ms: opened_ms + 5 * MINUTE,
                },
            )
            .unwrap()
        );
        assert!(h.held_for_import(account).unwrap().is_some());
    }

    // 3. A pre-backup capture already in the backup (`received_at_ms < since_ms`)
    // whose timestamp falls inside `[since_ms, now_ms]` still requires coverage.
    {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let backup_ms = T0 + HOUR;
        let opened_ms = backup_ms + HOUR;
        let pre_backup_future_ms = opened_ms + 30_000;

        at.clock.set(backup_ms - MINUTE);
        let rec = at.listen(0x99, 0, pre_backup_future_ms, 120_000);
        h.ingest(Observations::Listen {
            record: &rec,
            stamps: SendStamps {
                sent_at_ms: backup_ms - MINUTE,
                sent_mono_ms: 0,
                sent_boot: Id::from_bytes([0xef; 16]),
            },
        })
        .unwrap();
        hold(&at, backup_ms);

        at.clock.set(opened_ms);
        assert!(h.opened_restored(Some(account)).unwrap().is_some());
        at.clock.set(opened_ms + 5 * MINUTE);
        assert!(
            !h.release_hold(
                account,
                Span {
                    from_ms: 0,
                    to_ms: opened_ms,
                },
            )
            .unwrap()
        );
        assert!(h.held_for_import(account).unwrap().is_some());
    }
}

#[test]
fn release_hold_does_not_wedge_incremental_retry_after_interrupted_restore_sync() {
    use ritornel_source::Span;

    // An interrupted first restore sync 2 days after the backup leaves an
    // unplanned `server_wall` play and a pending delivery from `backup - 12.5d`
    // older than `SEND_WITHIN_MS` at retry time; the next incremental 14-day
    // sync still releases the hold instead of wedging.
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let day = 24 * HOUR;
    let backup_ms = T0 + 15 * day;
    let aged_ms = backup_ms - 12 * day - 12 * HOUR;

    at.clock.set(aged_ms + MINUTE);
    let pending_rec = at.listen(0x96, 0, aged_ms, 120_000);
    at.send(&pending_rec, PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, aged_ms - MINUTE).unwrap(), 1);

    let wall_rec = at.listen(0x97, 1, aged_ms + MINUTE, 120_000);
    at.library
        .history()
        .ingest(Observations::Listen {
            record: &wall_rec,
            stamps: SendStamps {
                sent_at_ms: aged_ms + 2 * MINUTE,
                sent_mono_ms: 0,
                sent_boot: Id::from_bytes([0xef; 16]),
            },
        })
        .unwrap();
    hold(&at, backup_ms);

    // Restored 2 days later; a retry incremental sync reads [backup - 12d, backup + 2d + 6h),
    // starting after `aged_ms` (which is now 14.75 days old and unscrobbleable).
    let retry_now = backup_ms + 2 * day + 6 * HOUR;
    at.clock.set(retry_now);
    assert!(h.opened_restored(Some(account)).unwrap().is_some());
    let retry_incremental = Span {
        from_ms: backup_ms - 12 * day,
        to_ms: retry_now,
    };
    assert!(h.release_hold(account, retry_incremental).unwrap());
    assert!(h.held_for_import(account).unwrap().is_none());
}

#[test]
fn release_hold_requires_coverage_for_satellite_retry_after_forward_clock_jump() {
    use ritornel_source::Span;

    // Sequence: backup at B with a linked satellite; satellite plays at B+2h
    // and the original hub scrobbles it, but the satellite loses the ack and
    // retains its outbox entry. Restored hub opens with a lagging clock at
    // B+1h and starts an import ending at B+1h30m. Mid-import, the hub clock
    // corrects forward to B+3h and the satellite retries the listen (monotonic
    // age dates it at B+2h). Both unplanned and planned, the satellite capture
    // must require import coverage rather than taking the hub-only exemption.
    for plan_before_release in [false, true] {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let sat_server = Id::from_bytes([0xab; 16]);
        at.library
            .register_server(sat_server, "Satellite", None)
            .unwrap();

        let backup_ms = T0 + HOUR;
        hold(&at, backup_ms);
        let lagging_open_ms = backup_ms + HOUR;
        at.clock.set(lagging_open_ms);
        assert!(h.opened_restored(Some(account)).unwrap().is_some());

        let corrected_now_ms = backup_ms + 3 * HOUR;
        let sat_play_ms = backup_ms + 2 * HOUR;
        at.clock.set(corrected_now_ms);
        let mut sat_rec = at.listen(0x9a, 0, sat_play_ms, 120_000);
        sat_rec.played_on_server_id = sat_server.into();
        h.ingest(Observations::Listen {
            record: &sat_rec,
            stamps: SendStamps {
                sent_at_ms: corrected_now_ms,
                sent_mono_ms: sat_rec.started_mono_ms + (corrected_now_ms - sat_play_ms),
                sent_boot: BOOT,
            },
        })
        .unwrap();
        if plan_before_release {
            assert_eq!(h.plan_deliveries(account, lagging_open_ms).unwrap(), 1);
        }

        // Lagging import [0, B + 1h30m) covers the backup and `since_ms` but
        // stops before the retried satellite play at B + 2h: hold must stay.
        let lagging_read = Span {
            from_ms: 0,
            to_ms: backup_ms + HOUR + 30 * MINUTE,
        };
        assert!(
            !h.release_hold(account, lagging_read).unwrap(),
            "plan_before_release={plan_before_release}"
        );
        assert!(h.held_for_import(account).unwrap().is_some());

        // Covering import brings back the echo and releases the hold without
        // planning a second send.
        scrobble_keyed(
            &at,
            account,
            b"sat-retry-echo",
            sat_play_ms / 1000,
            "Moss Arcade",
            "Paper Kites",
        );
        let covering_read = Span {
            from_ms: 0,
            to_ms: corrected_now_ms,
        };
        assert!(h.release_hold(account, covering_read).unwrap());
        assert!(h.held_for_import(account).unwrap().is_none());
        assert_eq!(
            h.delivery_counts(account).unwrap(),
            [("accepted".to_owned(), 1)],
            "plan_before_release={plan_before_release}"
        );
        assert_eq!(h.plan_deliveries(account, lagging_open_ms).unwrap(), 0);
    }
}
