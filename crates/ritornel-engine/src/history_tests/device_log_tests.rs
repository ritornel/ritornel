//! Logs of an invented player, read by the family that reads a real one's:
//! what is archived, what each line resolves to, and what is sent.

use std::collections::BTreeSet;
use std::sync::Arc;

use ritornel_contract::{DeviceDelivery, DeviceNotSent};
use ritornel_device::ClockPair;
use ritornel_device_rockbox::RockboxDriver;
use ritornel_domain::history::PlayRule;
use ritornel_history::hold_sending;
use ritornel_store::{InvalidationSet, WriteScope};
use rusqlite::types::ValueRef;

use ritornel_playback::test_helpers::{ALBUM, Track};

fn catalog(library: &LibraryStore, server: Id, tracks: &[Track]) -> (Vec<Id>, Vec<i64>) {
    ritornel_playback::test_helpers::try_catalog(library, server, tracks).unwrap()
}
use crate::testing::{CountingEntropy, FixedClock};
use crate::{
    DeviceLogIngested, DeviceLogInventory, DeviceLogRead, Error, Id, LibraryStore, Observations,
    SEND_WITHIN_MS, SendingTo, ServerStore, Settled, WriteRequest,
};

/// 2026-11-15 21:00:00 UTC, which a player set by it shows as its own time.
const T0: i64 = 1_794_776_400_000;
const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

/// Where two files of the album are on the player.
const KITES: &str = "Music/Moss Arcade/Tin Weather/01 Paper Kites.flac";
const LANTERN: &str = "Music/Moss Arcade/Tin Weather/02 Lanternfish.flac";

/// A library with a player whose two files were written a day before.
struct Rig {
    library: LibraryStore,
    clock: Arc<FixedClock>,
    server: Id,
    account: Id,
    target: Id,
}

const FULL_READ: ritornel_source::Span = ritornel_source::Span {
    from_ms: 0,
    to_ms: i64::MAX,
};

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
    catalog(&library, server.server_id, &ALBUM);
    let account = library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let rig = Rig {
        library,
        clock,
        server: server.server_id,
        account,
        target: Id::from_bytes([0xd1; 16]),
    };
    rig.player(1, rig.target, "serial");
    for (file, path) in [(1, KITES), (2, LANTERN)] {
        rig.write_file(1, file, path, T0 - DAY);
    }
    rig
}

fn request() -> WriteRequest {
    WriteRequest {
        method: "test.device_log",
        command: None,
        client: None,
    }
}

/// A time a device's clock shows, as its log writes it.
fn wall(at_ms: i64) -> i64 {
    at_ms / 1000
}

fn line(at_ms: i64, position_ms: i64, path: &str) -> String {
    format!("{}:{position_ms}:240000:/<HDD0>/{path}\n", wall(at_ms))
}

impl Rig {
    fn sql(&self, sql: String) {
        let scoped = request().scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
        self.library
            .write(scoped, move |write| {
                write.connection().execute_batch(&sql)?;
                Ok(String::new())
            })
            .unwrap();
    }

    /// A player set up, on a volume, in its first epoch.
    fn player(&self, row: i64, id: Id, serial: &str) {
        let pid: String = id.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
        self.sql(format!(
            "INSERT INTO device
               (id, public_uuid, kind, family, removable, name, setup, format_json, id3v1, layout,
                music_root, when_full, on_connect, read_plays, scrobble_plays, created_at_ms, rev)
             VALUES ({row}, X'{pid}', 'portable', 'rockbox', 1, 'Invented player', 'ready',
             '{{}}', 0,
                     'artist_album', 'Music', 'ask', 'nothing', 1, 1, 1, 1);
             INSERT INTO device_identity
               (device_id, transport, volume_serial, volume_bytes, first_seen_at_ms,
                last_seen_at_ms, rev)
             VALUES ({row}, 'mass_storage', '{serial}', 1000, 1, 1, 1);
             INSERT INTO device_epoch (id, device_id, number, root_uuid, started_at_ms, rev)
             VALUES ({row}, {row}, 1, randomblob(16), 1, 1);"
        ));
    }

    /// The player in `row` was sent the album's `file`, at `path`.
    fn write_file(&self, row: i64, file: i64, path: &str, at_ms: i64) {
        self.sql(format!(
            "INSERT INTO device_object
               (device_id, epoch_id, track_id, source_item_id, source_revision_id,
                object_key, projection_key, size_bytes, sampled_hash, file_hash, written_at_ms,
                rev)
             SELECT {row}, {row}, a.track_id, a.source_item_id, si.current_revision_id,
                    '{path}', zeroblob(32), 9, zeroblob(32), zeroblob(32), {at_ms}, 1
             FROM placement a JOIN source_item si ON si.id = a.source_item_id
             WHERE a.source_item_id = {file}"
        ));
    }

    fn end_file(&self, path: &str, at_ms: i64) {
        self.sql(format!(
            "UPDATE device_object SET ended_at_ms = {at_ms}, end_reason = 'replaced'
             WHERE object_key = '{path}' AND ended_at_ms IS NULL"
        ));
    }

    fn forget(&self, row: i64) {
        self.sql(format!(
            "UPDATE device SET setup = 'forgotten', forgotten_at_ms = 1 WHERE id = {row}"
        ));
    }

    fn read_by(&self, target: Id, log: &str, clock: Option<ClockPair>) -> DeviceLogIngested {
        self.library
            .history()
            .ingest_device_log(
                &DeviceLogRead {
                    target,
                    log: "playback.log",
                    bytes: log.as_bytes(),
                    host: self.server,
                    clock,
                    host_zone: Some("Etc/UTC"),
                },
                &RockboxDriver::default(),
                &DeviceLogInventory::default(),
            )
            .unwrap()
    }

    /// Reads the log now, with a clock that agrees.
    fn read(&self, log: &str) -> DeviceLogIngested {
        let now = self.clock.now();
        self.read_by(
            self.target,
            log,
            Some(ClockPair {
                device_ms: now + 2_000,
                host_ms: now,
            }),
        )
    }

    fn rows(&self, sql: &str) -> Vec<String> {
        let sql = sql.to_owned();
        self.library
            .read(move |connection| {
                let mut statement = connection.prepare(&sql)?;
                let columns = statement.column_count();
                let rows = statement.query_map([], |row| {
                    (0..columns)
                        .map(|column| {
                            Ok(match row.get_ref(column)? {
                                ValueRef::Null => "-".to_owned(),
                                ValueRef::Integer(n) => n.to_string(),
                                ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                                other => format!("{other:?}"),
                            })
                        })
                        .collect::<rusqlite::Result<Vec<String>>>()
                        .map(|columns| columns.join(" "))
                })?;
                Ok(rows.collect::<Result<_, _>>()?)
            })
            .unwrap()
    }

    /// Each play: when, whether it counts, its basis, and its recording.
    fn plays(&self) -> Vec<String> {
        self.rows("SELECT event_at_ms, counts, clock_basis, outcome FROM play_event ORDER BY id")
    }

    fn plan(&self) -> usize {
        self.library
            .history()
            .plan_deliveries(self.account, 0)
            .unwrap()
    }

    fn due(&self) -> Vec<crate::Due> {
        self.library
            .history()
            .take_due_deliveries(self.account, 0, 50)
            .unwrap()
    }

    fn withdrawn(&self) -> Vec<String> {
        self.rows("SELECT detail FROM history_delivery WHERE state = 'withdrawn' ORDER BY id")
    }

    fn deliveries(&self) -> Vec<DeviceDelivery> {
        let sending = SendingTo {
            account: self.account,
            from_ms: 0,
        };
        let (total, plays) = self
            .library
            .history()
            .device_plays(self.target, Some(sending), 0, 100)
            .unwrap();
        assert_eq!(total, plays.len() as u64);
        let counts = self
            .library
            .history()
            .device_play_counts(self.target, Some(sending))
            .unwrap();
        assert_eq!(counts.count, total);
        plays.into_iter().map(|play| play.delivery).collect()
    }

    /// A rebuild finds nothing to change.
    fn stands(&self) {
        let before =
            ritornel_history::test_helpers::derived_history(&self.library.history()).unwrap();
        self.library
            .history()
            .rebuild_history(request(), false, |_| String::new())
            .unwrap();
        assert_eq!(
            ritornel_history::test_helpers::derived_history(&self.library.history()).unwrap(),
            before
        );
    }

    /// The service lists a scrobble of `title` at `at_ms`.
    fn scrobbled(&self, at_ms: i64, title: &str) {
        let batch = ritornel_source::Batch {
            records: vec![ritornel_source::ImportRecord {
                source_key: format!("{title}{at_ms}").into_bytes(),
                played_at_ms: at_ms,
                track: ritornel_source::TrackText {
                    artist: "Moss Arcade".to_owned(),
                    album: Some("Tin Weather".to_owned()),
                    title: title.to_owned(),
                },
                ids: ritornel_source::Identifiers::default(),
                payload_json: "{}".to_owned(),
            }],
            span: ritornel_source::Span {
                from_ms: at_ms,
                to_ms: at_ms + 1000,
            },
            cursor: "{}".to_owned(),
        };
        self.library
            .history()
            .ingest(Observations::Imports {
                account: self.account,
                batch: &batch,
                full: false,
            })
            .unwrap();
    }
}

impl FixedClock {
    fn now(&self) -> i64 {
        use crate::Clock;
        self.now_ms()
    }
}

#[test]
fn a_log_read_again_adds_nothing_one_that_grew_adds_its_new_lines_and_only_whole_lines_are_taken() {
    let at = rig();
    let first = format!("# Started\n{}", line(T0 - HOUR, 240_000, KITES));
    let cut = line(T0 - MINUTE, 200_000, LANTERN);
    let log = format!("{first}{}", &cut[..20]);
    let done = at.read(&log);
    assert_eq!((done.lines, done.matched, done.copies), (1, 1, 0));
    let held = || {
        at.rows(
            "SELECT byte_offset, length(bytes) FROM device_read
             WHERE kind = 'device_log' AND bytes IS NOT NULL ORDER BY id",
        )
    };
    assert_eq!(held(), [format!("0 {}", first.len())]);
    // The read is told by all of it, its cut line included.
    let told = |log: &str| {
        let hash = blake3::hash(log.as_bytes()).to_hex().to_uppercase();
        format!("{} {hash}", log.len())
    };
    let newest = || {
        at.rows(
            "SELECT file_bytes, hex(file_hash) FROM device_read
             WHERE kind = 'device_log' ORDER BY id DESC LIMIT 1",
        )
    };
    assert_eq!(newest(), [told(&log)]);
    // The same, then with the line it was cut in made whole.
    at.clock.set(T0 + MINUTE);
    assert_eq!(at.read(&log), DeviceLogIngested::default());
    at.clock.set(T0 + 2 * MINUTE);
    let grown = format!("{first}{cut}# after it\n");
    assert_eq!(at.read(&grown).lines, 1);
    assert_eq!(newest(), [told(&grown)]);
    assert_eq!(
        held(),
        [
            format!("0 {}", first.len()),
            format!("{} {}", first.len(), cut.len() + "# after it\n".len())
        ]
    );
    assert_eq!(
        at.rows(
            "SELECT generation, read_at_ms, host_zone FROM device_read
             WHERE kind = 'device_log' ORDER BY id",
        ),
        [
            format!("1 {T0} Etc/UTC"),
            format!("1 {} Etc/UTC", T0 + 2 * MINUTE)
        ]
    );
    assert_eq!(
        at.plays(),
        [
            format!("{} 1 device_wall listened", T0 - HOUR - 240_000),
            format!("{} 1 device_wall listened", T0 - MINUTE - 200_000)
        ]
    );
    // The observation keeps the line, and the local time the player showed.
    assert_eq!(
        at.rows(
            "SELECT json_extract(record, '$.line'), local_date_ymd, local_hour
             FROM history_observation WHERE kind = 'device_log' ORDER BY id LIMIT 1"
        ),
        [format!(
            "{} 20261115 20",
            line(T0 - HOUR, 240_000, KITES).trim_end()
        )]
    );
    at.stands();
}

#[test]
fn a_line_is_of_the_file_that_held_its_path_then_and_an_undated_one_of_the_only_one_since() {
    let at = rig();
    // Another track's file took the path two hours ago.
    at.end_file(KITES, T0 - 2 * HOUR);
    at.write_file(1, 4, KITES, T0 - 2 * HOUR);
    let reset = 946_685_416_000;
    at.read(&format!(
        "{}{}{}{}{}",
        line(T0 - 3 * HOUR, 240_000, KITES),
        line(T0 - HOUR, 240_000, KITES),
        // Its clock fell back, and two files had the path since ever.
        line(reset, 240_000, KITES),
        line(reset, 240_000, LANTERN),
        line(T0 - HOUR, 240_000, "Music/theirs.mp3"),
    ));
    let matched = "SELECT json_extract(d.record, '$.order'), so.source_item_id,
                json_extract(d.record, '$.possibleRepeat')
         FROM history_observation d LEFT JOIN device_object so ON so.id = d.device_object_id
         WHERE d.kind = 'device_log' ORDER BY d.id";
    assert_eq!(
        at.rows(matched),
        ["0 1 0", "1 4 0", "2 - 0", "3 2 0", "4 - 0"]
    );
    // What resolved to no file makes no play, and is kept with its path.
    assert_eq!(
        at.plays(),
        [
            format!("{} 1 device_wall listened", T0 - 3 * HOUR - 240_000),
            format!("{} 1 device_wall listened", T0 - HOUR - 240_000),
            "- 1 none listened".to_owned()
        ]
    );
    assert_eq!(
        at.rows("SELECT not_before_ms, not_after_ms FROM play_event WHERE event_at_ms IS NULL"),
        [format!("{} {T0}", T0 - DAY)]
    );
    let (_, plays) = at
        .library
        .history()
        .device_plays(at.target, None, 0, 10)
        .unwrap();
    let shown: Vec<_> = plays
        .iter()
        .map(|play| (play.title.as_deref(), play.path.as_deref(), play.at_ms))
        .collect();
    assert_eq!(
        shown,
        [
            (None, Some("Music/theirs.mp3"), None),
            (Some("Lanternfish"), None, None),
            (None, Some(KITES), None),
            (Some("Salt Road"), None, Some(T0 - HOUR - 240_000)),
            (Some("Paper Kites"), None, Some(T0 - 3 * HOUR - 240_000)),
        ]
    );
    // Since that read, only the one file had the path.
    at.clock.set(T0 + HOUR);
    at.read(&format!(
        "{}{}{}{}{}{}",
        line(T0 - 3 * HOUR, 240_000, KITES),
        line(T0 - HOUR, 240_000, KITES),
        line(reset, 240_000, KITES),
        line(reset, 240_000, LANTERN),
        line(T0 - HOUR, 240_000, "Music/theirs.mp3"),
        line(reset + 1000, 240_000, KITES),
    ));
    assert_eq!(at.rows(matched).last().unwrap(), "5 4 0");
    at.stands();
}

#[test]
fn a_line_is_of_its_file_however_the_players_music_folder_was_spelled() {
    for spelled in ["music", "MUSIC", "mUsIc"] {
        let at = rig();
        let logged = KITES.replacen("Music", spelled, 1);
        let read = at.read(&line(T0 - HOUR, 240_000, &logged));
        assert_eq!((read.lines, read.matched), (1, 1), "{spelled}");
        // It is dated and sent as any other, and its line is kept as it was.
        assert_eq!(
            at.plays(),
            [format!("{} 1 device_wall listened", T0 - HOUR - 240_000)]
        );
        assert_eq!(
            at.rows(
                "SELECT CAST(bytes AS TEXT) FROM device_read
                 WHERE kind = 'device_log' AND bytes IS NOT NULL",
            ),
            [line(T0 - HOUR, 240_000, &logged)]
        );
        at.stands();
    }
}

#[test]
fn case_folded_relative_paths_match_while_unrelated_folders_do_not() {
    let at = rig();
    let lower = KITES.to_lowercase();
    let log = [
        // Case differences below the music folder resolve against the folded key.
        line(T0 - HOUR, 240_000, &lower),
        // A folder whose name only begins alike, one inside another, and a
        // file of that name still do not match.
        line(T0 - HOUR, 240_000, &KITES.replacen("Music", "music2", 1)),
        line(T0 - HOUR, 240_000, &format!("music/{KITES}")),
        line(T0 - HOUR, 240_000, "music"),
    ]
    .concat();
    let read = at.read(&log);
    assert_eq!((read.lines, read.matched), (4, 1));
    assert_eq!(
        at.plays(),
        [format!("{} 1 device_wall listened", T0 - HOUR - 240_000)]
    );
}

#[test]
fn a_log_that_starts_over_is_a_new_generation_whose_dated_copies_count_once() {
    let at = rig();
    let reset = 946_685_416_000;
    let dated = line(T0 - HOUR, 240_000, KITES);
    let undated = line(reset, 240_000, LANTERN);
    let theirs = line(T0 - HOUR, 240_000, "Music/theirs.mp3");
    at.read(&format!("{dated}{undated}{theirs}"));
    at.clock.set(T0 + HOUR);
    let new = line(T0 + MINUTE, 240_000, LANTERN);
    // It opens differently, and repeats what it held.
    let again = format!("# restarted\n{dated}{undated}{theirs}{new}");
    let done = at.read(&again);
    assert_eq!(
        (done.lines, done.copies, done.possible_repeats),
        (3, 1, 2),
        "a time that says nothing does not tell a copy from a second play"
    );
    assert_eq!(
        at.rows(
            "SELECT generation, byte_offset FROM device_read
             WHERE kind = 'device_log' AND byte_offset IS NOT NULL ORDER BY id",
        ),
        ["1 0", "2 0"]
    );
    assert_eq!(
        at.plays(),
        [
            format!("{} 1 device_wall listened", T0 - HOUR - 240_000),
            "- 1 none listened".to_owned(),
            "- 0 none unknown".to_owned(),
            format!("{} 1 device_wall listened", T0 + MINUTE - 240_000),
        ]
    );
    // It is still a generation to extend.
    at.clock.set(T0 + 2 * HOUR);
    assert_eq!(at.read(&again), DeviceLogIngested::default());
    // A shorter one is another, though it opens the same, and an empty one
    // is nothing.
    let done = at.read(&format!("# restarted\n{dated}"));
    assert_eq!((done.lines, done.copies), (0, 1));
    assert_eq!(
        at.rows("SELECT max(generation) FROM device_read WHERE kind = 'device_log'"),
        ["3"]
    );
    // A possible repeat is neither counted nor sent.
    assert_eq!(at.plan(), 2);
    assert!(at.deliveries().contains(&DeviceDelivery::NotSent {
        why: DeviceNotSent::Undated
    }));
    at.stands();
}

#[test]
fn a_rotated_log_drops_a_dated_copy_even_if_the_file_has_changed() {
    let at = rig();
    let path = KITES.replacen("Music/", "music/", 1);
    let old = line(T0 - HOUR, 240_000, &path);
    assert_eq!(at.read(&old).matched, 1);
    at.clock.set(T0 + HOUR);
    let new = line(T0 + MINUTE, 240_000, &path);
    let rotated = format!("# restarted\n{old}{new}");
    let changed = at
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT id FROM device_object WHERE object_key = ?1",
                [KITES],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    let done = at
        .library
        .history()
        .ingest_device_log(
            &DeviceLogRead {
                target: at.target,
                log: "playback.log",
                bytes: rotated.as_bytes(),
                host: at.server,
                clock: None,
                host_zone: Some("Etc/UTC"),
            },
            &RockboxDriver::default(),
            &DeviceLogInventory {
                changed_objects: BTreeSet::from([changed]),
                ambiguous_paths: BTreeSet::new(),
                run: None,
            },
        )
        .unwrap();
    assert_eq!((done.lines, done.copies, done.matched), (1, 1, 0));
    assert_eq!(
        at.rows("SELECT count(*) FROM history_observation WHERE kind = 'device_log'"),
        ["2"]
    );
    at.stands();
}

#[test]
fn a_log_found_emptied_is_a_new_generation_though_it_next_holds_the_same() {
    let reset = 946_685_416_000;
    let undated = line(reset, 240_000, KITES);
    let dated = line(T0 - HOUR, 240_000, LANTERN);
    let log = format!("{undated}{dated}");
    // Emptied, or down to a line that is not whole.
    for emptied in ["", "94668", "# starte"] {
        let at = rig();
        at.read(&log);
        at.clock.set(T0 + HOUR);
        assert_eq!(at.read(emptied), DeviceLogIngested::default());
        // Found so again, there is nothing more to say.
        assert_eq!(at.read(emptied), DeviceLogIngested::default());
        assert_eq!(
            at.rows(
                "SELECT generation, file_bytes FROM device_read
                 WHERE kind = 'device_log' ORDER BY id"
            ),
            [format!("1 {}", log.len()), format!("2 {}", emptied.len())]
        );
        // The same lines again: the dated one is a copy, and the other may be
        // a second play.
        at.clock.set(T0 + 2 * HOUR);
        let done = at.read(&log);
        assert_eq!(
            (done.lines, done.copies, done.possible_repeats),
            (1, 1, 1),
            "{emptied:?}"
        );
        assert_eq!(
            at.rows(
                "SELECT generation, byte_offset FROM device_read
             WHERE kind = 'device_log' AND byte_offset IS NOT NULL ORDER BY id",
            ),
            ["1 0", "2 0"]
        );
        assert_eq!(at.plays().len(), 3);
        at.stands();
    }
    // One that never held a line has none to lose.
    let at = rig();
    assert_eq!(at.read(""), DeviceLogIngested::default());
    assert_eq!(
        at.rows("SELECT count(*) FROM device_read WHERE kind = 'device_log'"),
        ["0"]
    );
}

#[test]
fn a_play_at_the_moment_a_file_took_over_is_of_the_new_one_and_of_neither_where_two_overlap() {
    let at = rig();
    let turn = T0 - 2 * HOUR;
    at.end_file(KITES, turn);
    at.write_file(1, 4, KITES, turn);
    // Two that a record made by another rule left held at once.
    at.write_file(1, 3, LANTERN.replace("02", "03").as_str(), T0 - DAY);
    at.end_file(&LANTERN.replace("02", "03"), turn);
    at.sql(format!(
        "DROP TRIGGER device_object_ends_once;
         UPDATE device_object SET object_key = '{LANTERN}' WHERE object_key = '{}'",
        LANTERN.replace("02", "03")
    ));
    at.read(&format!(
        "{}{}{}{}",
        line(turn - 1000, 240_000, KITES),
        line(turn, 240_000, KITES),
        line(turn - HOUR, 240_000, LANTERN),
        line(turn + HOUR, 240_000, LANTERN),
    ));
    assert_eq!(
        at.rows(
            "SELECT so.source_item_id FROM history_observation d
             LEFT JOIN device_object so ON so.id = d.device_object_id
             WHERE d.kind = 'device_log' ORDER BY d.id"
        ),
        ["1", "4", "-", "2"]
    );
    assert_eq!(at.plays().len(), 3);
    at.stands();
}

#[test]
fn a_possible_repeat_that_a_zone_dates_later_takes_no_play_of_another_log() {
    let at = rig();
    let other = Id::from_bytes([0xd2; 16]);
    at.player(2, other, "another");
    at.write_file(2, 1, KITES, T0 - DAY);
    // By UTC it is later than the read, and so is the same in a log that
    // started over.
    let ahead = 9 * HOUR;
    let one = line(T0 - HOUR + ahead, 240_000, KITES);
    at.read_by(other, &one, None);
    let again = at.read_by(other, &format!("# restarted\n{one}"), None);
    assert_eq!((again.lines, again.possible_repeats), (1, 1));
    let opening = line(946_685_416_000, 1, "Music/theirs.mp3");
    at.read(&opening);
    // The players' clocks turn out to be Tokyo's.
    let listener = at.library.history().default_listener().unwrap().unwrap();
    at.library
        .history()
        .set_zone_periods(
            request(),
            listener,
            None,
            vec![crate::ZonePeriodRow {
                zone_name: "Asia/Tokyo".to_owned(),
                from_ms: None,
                to_ms: None,
            }],
            |_| String::new(),
        )
        .unwrap();
    assert_eq!(
        at.plays(),
        [
            format!("{} 1 device_wall listened", T0 - HOUR - 240_000),
            format!("{} 0 device_wall unknown", T0 - HOUR - 240_000)
        ]
    );
    let log = format!("{opening}{one}{one}");
    let clock = Some(ClockPair {
        device_ms: T0 + ahead,
        host_ms: T0,
    });
    // The first joins the one play there is (`other`'s play plus the one new
    // play from `at.target` are planned; `other`'s `possible_repeat` is not).
    assert_eq!(at.plan(), 1);
    at.read_by(at.target, &log, clock);
    assert_eq!(at.plays().len(), 3);
    assert_eq!(at.plan(), 1);
    at.stands();
}

#[test]
fn an_undated_play_is_not_of_a_file_that_ended_as_it_began() {
    // A clock set back: the file was replaced at the moment it was written.
    let at = rig();
    at.end_file(KITES, T0 - DAY);
    at.write_file(1, 4, KITES, T0 - DAY);
    let reset = 946_685_416_000;
    at.read(&format!(
        "{}{}",
        line(reset, 240_000, KITES),
        line(T0 - HOUR, 240_000, KITES)
    ));
    let matched = "SELECT so.source_item_id FROM history_observation d
         LEFT JOIN device_object so ON so.id = d.device_object_id
         WHERE d.kind = 'device_log' ORDER BY d.id";
    assert_eq!(at.rows(matched), ["4", "4"]);
    // With nothing after it, it is of no file.
    let at = rig();
    at.end_file(KITES, T0 - DAY);
    at.read(&line(reset, 240_000, KITES));
    assert_eq!(at.rows(matched), ["-"]);
    // One that ended a millisecond after it began still keeps its bounds in order.
    let at = rig();
    at.read(&line(reset, 240_000, KITES));
    at.end_file(KITES, T0 - DAY + 1);
    at.library
        .history()
        .rebuild_history(request(), false, |_| String::new())
        .unwrap();
    assert_eq!(
        at.rows("SELECT not_before_ms, not_after_ms FROM play_event"),
        [format!("{0} {0}", T0 - DAY)]
    );
}

#[test]
fn a_log_is_not_ingested_until_its_player_is_set_up_and_its_plays_are_read() {
    let agreed = Some(ClockPair {
        device_ms: T0,
        host_ms: T0,
    });
    let written = "SELECT (SELECT count(*) FROM device_read WHERE kind = 'device_log')
         + (SELECT count(*) FROM history_endpoint WHERE kind = 'device_log')
         + (SELECT count(*) FROM history_observation)
         + (SELECT count(*) FROM device WHERE last_read_at_ms IS NOT NULL
            OR endpoint_id IS NOT NULL)";
    let log = format!(
        "{}{}{}",
        line(T0 - HOUR, 240_000, KITES),
        line(T0 - 2 * HOUR, 20_000, LANTERN),
        line(T0 - HOUR, 240_000, "Music/theirs.mp3")
    );
    let driver = RockboxDriver::default();
    for unread in ["setup = 'new'", "setup = 'ignored'", "read_plays = 0"] {
        let at = rig();
        at.sql(format!("UPDATE device SET {unread}"));
        let read = DeviceLogRead {
            target: at.target,
            log: "playback.log",
            bytes: log.as_bytes(),
            host: at.server,
            clock: agreed,
            host_zone: Some("Etc/UTC"),
        };
        assert!(
            at.library
                .history()
                .ingest_device_log(&read, &driver, &DeviceLogInventory::default())
                .is_err()
        );
        assert_eq!(at.rows(written), ["0"], "{unread}");
    }
}

#[test]
fn a_matched_dated_play_whose_clock_was_checked_is_sent_once_and_its_echo_joins_it() {
    let at = rig();
    assert_eq!(
        at.library.history().device_connect_by(at.target).unwrap(),
        None
    );
    at.read(&line(T0 - HOUR, 240_000, KITES));
    assert_eq!(
        at.library.history().device_connect_by(at.target).unwrap(),
        Some(T0 + SEND_WITHIN_MS)
    );
    assert_eq!(at.deliveries(), [DeviceDelivery::Pending]);
    assert_eq!((at.plan(), at.plan()), (1, 0));
    let [due] = at.due().try_into().unwrap();
    assert_eq!(
        (due.title.as_str(), due.timestamp_s),
        ("Paper Kites", (T0 - HOUR - 240_000) / 1000)
    );
    at.library
        .history()
        .settle_deliveries(vec![(
            due.delivery,
            Settled::Accepted {
                artist: due.artist,
                title: due.title,
            },
        )])
        .unwrap();
    assert_eq!(at.deliveries(), [DeviceDelivery::Accepted]);
    at.scrobbled(T0 - HOUR - 240_000, "Paper Kites");
    assert_eq!(at.plays().len(), 1);
    assert_eq!(
        at.rows("SELECT joined_by FROM play_event_observation WHERE role = 'corroborating'"),
        ["echo"]
    );
    // The log read again sends nothing again.
    at.clock.set(T0 + HOUR);
    at.read(&line(T0 - HOUR, 240_000, KITES));
    assert_eq!((at.plan(), at.due().len()), (0, 0));
    at.stands();
}

#[test]
fn anything_else_is_kept_and_says_why_it_is_not_sent() {
    let not = |why| [DeviceDelivery::NotSent { why }];
    let agreed = |now| {
        Some(ClockPair {
            device_ms: now,
            host_ms: now,
        })
    };
    // No clock was seen at the read: opt-in scrobbling passes.
    let at = rig();
    at.read_by(at.target, &line(T0 - HOUR, 240_000, KITES), None);
    assert_eq!(at.deliveries(), [DeviceDelivery::Pending]);
    assert_eq!(at.plan(), 1);
    // Checked and two minutes out: withheld as clock_wrong.
    let at = rig();
    at.read_by(
        at.target,
        &line(T0 - HOUR, 240_000, KITES),
        Some(ClockPair {
            device_ms: T0 + 2 * MINUTE,
            host_ms: T0,
        }),
    );
    assert_eq!(at.plan(), 0);
    assert_eq!(at.deliveries(), not(DeviceNotSent::ClockWrong));
    for (path, at_ms, why) in [
        ("Music/theirs.mp3", T0 - HOUR, DeviceNotSent::Unmatched),
        (KITES, T0 - 2 * DAY, DeviceNotSent::Undated),
        (KITES, T0 + MINUTE, DeviceNotSent::Undated),
    ] {
        let at = rig();
        at.read(&line(at_ms, 240_000, path));
        assert_eq!(at.plan(), 0, "{why:?}");
        assert_eq!(at.deliveries(), not(why));
    }
    // A skip is no play.
    let at = rig();
    at.read(&line(T0 - HOUR, 20_000, KITES));
    assert_eq!((at.plan(), at.deliveries().len()), (0, 0));
    // The player's scrobbling is off, or its plays are no longer read, or it
    // was forgotten.
    for off in [
        "scrobble_plays = 0",
        "read_plays = 0",
        "setup = 'forgotten', forgotten_at_ms = 1",
    ] {
        let at = rig();
        at.read(&line(T0 - HOUR, 240_000, KITES));
        at.sql(format!("UPDATE device SET {off}"));
        assert_eq!(at.plan(), 0, "{off}");
        assert_eq!(at.deliveries(), not(DeviceNotSent::ScrobblingOff));
        assert_eq!(
            at.library.history().device_connect_by(at.target).unwrap(),
            None
        );
    }
    // The account's is off, or came on after the play.
    let at = rig();
    at.read(&line(T0 - HOUR, 240_000, KITES));
    assert_eq!(
        at.library
            .history()
            .plan_deliveries(at.account, T0)
            .unwrap(),
        0
    );
    let late = SendingTo {
        account: at.account,
        from_ms: T0,
    };
    for sending in [None, Some(late)] {
        let (_, plays) = at
            .library
            .history()
            .device_plays(at.target, sending, 0, 9)
            .unwrap();
        assert_eq!(
            [plays[0].delivery.clone()],
            not(DeviceNotSent::ScrobblingOff)
        );
    }
    // Thirteen days, to the millisecond (checked on the derived start instant).
    let at = rig();
    at.sql(
        "DROP TRIGGER device_object_ends_once; UPDATE device_object SET written_at_ms = 1".into(),
    );
    let edge = T0 - SEND_WITHIN_MS + 240_000;
    at.read_by(
        at.target,
        &format!(
            "{}{}",
            line(edge, 240_000, KITES),
            line(edge - 1000, 240_000, LANTERN)
        ),
        agreed(T0),
    );
    assert_eq!(at.plan(), 1);
    assert_eq!(
        at.deliveries()[1],
        not(DeviceNotSent::TooOld)[0],
        "the older one"
    );
}

#[test]
fn the_settings_and_the_window_are_asked_again_when_a_play_is_sent() {
    for (change, why) in [
        (
            "UPDATE device SET scrobble_plays = 0",
            "its player's scrobbling is off, or its clock was wrong",
        ),
        (
            "UPDATE device SET setup = 'forgotten', forgotten_at_ms = 1",
            "its player's scrobbling is off, or its clock was wrong",
        ),
        ("", "its play is too old for Last.fm to take"),
    ] {
        let at = rig();
        at.read(&line(T0 - HOUR, 240_000, KITES));
        assert_eq!(at.plan(), 1);
        match change {
            "" => at.clock.set(T0 + SEND_WITHIN_MS),
            change => at.sql(change.to_owned()),
        }
        assert!(at.due().is_empty(), "{why}");
        assert_eq!(at.withdrawn(), [why]);
        assert_eq!(at.deliveries(), [DeviceDelivery::Withdrawn]);
    }
    // And the account's, from when it was last turned on.
    let at = rig();
    at.read(&line(T0 - HOUR, 240_000, KITES));
    at.plan();
    assert!(
        at.library
            .history()
            .take_due_deliveries(at.account, T0, 50)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        at.withdrawn(),
        ["its play is from before scrobbling was turned on"]
    );
    // A play the account has from elsewhere already is not sent again.
    let at = rig();
    at.scrobbled(T0 - HOUR - 240_000, "Paper Kites");
    at.read(&line(T0 - HOUR, 240_000, KITES));
    assert_eq!(at.plan(), 0);
    assert_eq!(
        at.withdrawn(),
        [ritornel_history::test_helpers::ALREADY_SCROBBLED]
    );
}

#[test]
fn after_a_restore_a_players_plays_wait_for_the_import_and_none_is_sent_twice() {
    let restore = |at: &Rig| {
        let scoped = request().scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
        at.library
            .write(scoped, move |write| {
                hold_sending(write.connection(), T0)?;
                Ok(String::new())
            })
            .unwrap();
    };
    let log = format!(
        "{}{}",
        line(T0 - HOUR, 240_000, KITES),
        line(T0 - 30 * MINUTE, 240_000, LANTERN)
    );
    // Both were read before the backup; one was sent after it.
    let at = rig();
    at.read(&log);
    restore(&at);
    assert_eq!(at.plan(), 2);
    assert!(at.due().is_empty(), "held until an import");
    at.scrobbled(T0 - HOUR - 240_000, "Paper Kites");
    super::assert_non_catalog_commit(&at.library, InvalidationSet::STATS, || {
        assert!(
            at.library
                .history()
                .release_hold(at.account, FULL_READ)
                .unwrap()
        );
    });
    let sent: Vec<String> = at.due().into_iter().map(|due| due.title).collect();
    assert_eq!(sent, ["Lanternfish"]);
    assert_eq!(at.plays().len(), 2);
    at.stands();
    // Neither was: the log is read again only once the import has run, and
    // by then its clock disagreed — the already-scrobbled play still
    // reconciles while the unsent play stays held back.
    let at = rig();
    restore(&at);
    at.scrobbled(T0 - HOUR - 240_000, "Paper Kites");
    assert!(
        at.library
            .history()
            .release_hold(at.account, FULL_READ)
            .unwrap()
    );
    at.clock.set(T0 + HOUR);
    at.read_by(
        at.target,
        &log,
        Some(ClockPair {
            device_ms: T0 + 3 * HOUR,
            host_ms: T0 + HOUR,
        }),
    );
    assert_eq!(
        at.library.history().delivery_counts(at.account).unwrap(),
        [("accepted".to_owned(), 1)]
    );
    assert_eq!((at.plan(), at.plays().len()), (0, 2));
    at.stands();
    // With no clock reported at all, the already-scrobbled play reconciles
    // and the unsent play is planned once.
    let at = rig();
    restore(&at);
    at.scrobbled(T0 - HOUR - 240_000, "Paper Kites");
    assert!(
        at.library
            .history()
            .release_hold(at.account, FULL_READ)
            .unwrap()
    );
    at.clock.set(T0 + HOUR);
    at.read_by(at.target, &log, None);
    assert_eq!(
        at.library.history().delivery_counts(at.account).unwrap(),
        [("accepted".to_owned(), 1)]
    );
    assert_eq!((at.plan(), at.plays().len()), (1, 2));
    at.stands();
}

/// A delivery waiting in a restored library may have been sent at its own
/// second, or, after a zone set since moved its play, at the play's.
#[test]
fn restored_delivery_matches_at_its_own_second_or_its_moved_plays() {
    for moved_by in [0, 5 * HOUR] {
        let at = rig();
        let ended = T0 - 6 * HOUR;
        at.read_by(at.target, &line(ended, 240_000, KITES), None);
        assert_eq!(at.plan(), 1);
        let scoped = request().scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
        at.library
            .write(scoped, move |write| {
                hold_sending(write.connection(), T0)?;
                Ok(String::new())
            })
            .unwrap();
        let listener = at.library.history().default_listener().unwrap().unwrap();
        let zone = crate::ZonePeriodRow {
            zone_name: "America/New_York".to_owned(),
            from_ms: None,
            to_ms: None,
        };
        at.library
            .history()
            .set_zone_periods(request(), listener, None, vec![zone], |_| String::new())
            .unwrap();
        // Corrected, so only the second can say it is the play's.
        at.scrobbled(ended - 240_000 + moved_by, "Paper Kites (Live)");
        assert!(
            at.library
                .history()
                .release_hold(at.account, FULL_READ)
                .unwrap()
        );
        assert_eq!(
            at.library.history().delivery_counts(at.account).unwrap(),
            [("accepted".to_owned(), 1)],
            "{moved_by}"
        );
    }
}

#[test]
fn restored_device_log_ingested_after_forward_clock_jump_keeps_hold_until_covered() {
    // Sequence: backup at B; restored hub opens with a lagging clock at B + 1h
    // and starts an import bounded by that clock; while the import runs, the
    // hub clock corrects forward to B + 3h and a Rockbox player reconnects with
    // a play dated B + 2h (already scrobbled by the original hub). Both when
    // unplanned and when queued as pending, the portable log play must NOT be
    // exempted as a post-restore capture; the hold stays until a covering
    // import reconciles it without resending.
    for plan_before_release in [false, true] {
        let at = rig();
        let backup_ms = T0;
        let scoped = request().scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
        at.library
            .write(scoped, move |write| {
                hold_sending(write.connection(), backup_ms)?;
                Ok(String::new())
            })
            .unwrap();

        let lagging_open_ms = backup_ms + HOUR;
        at.clock.set(lagging_open_ms);
        assert!(
            at.library
                .history()
                .opened_restored(Some(at.account))
                .unwrap()
                .is_some()
        );

        // Hub clock corrects forward while the lagging import is in flight, and
        // the portable player reconnects with a play ended at B + 2h + 4m
        // (start at B + 2h).
        let corrected_now_ms = backup_ms + 3 * HOUR;
        at.clock.set(corrected_now_ms);
        let played_at_ms = backup_ms + 2 * HOUR;
        let ended_at_ms = played_at_ms + 240_000;
        at.read_by(at.target, &line(ended_at_ms, 240_000, KITES), None);
        if plan_before_release {
            assert_eq!(
                at.library
                    .history()
                    .plan_deliveries(at.account, lagging_open_ms)
                    .unwrap(),
                1
            );
        }

        // The lagging import [0, B + 1h + 30m) covers the backup and `since_ms`
        // but stops before the portable play at B + 2h: the hold must stay.
        let lagging_read = ritornel_source::Span {
            from_ms: 0,
            to_ms: backup_ms + HOUR + 30 * 60_000,
        };
        assert!(
            !at.library
                .history()
                .release_hold(at.account, lagging_read)
                .unwrap(),
            "plan_before_release={plan_before_release}"
        );
        assert!(
            at.library
                .history()
                .held_for_import(at.account)
                .unwrap()
                .is_some()
        );

        // A covering import brings back the echo from Last.fm and releases the
        // hold, reconciling the portable play as accepted without resending.
        at.scrobbled(played_at_ms, "Paper Kites");
        let covering_read = ritornel_source::Span {
            from_ms: 0,
            to_ms: corrected_now_ms,
        };
        assert!(
            at.library
                .history()
                .release_hold(at.account, covering_read)
                .unwrap()
        );
        assert!(
            at.library
                .history()
                .held_for_import(at.account)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            at.library.history().delivery_counts(at.account).unwrap(),
            [("accepted".to_owned(), 1)],
            "plan_before_release={plan_before_release}"
        );
        assert_eq!(
            at.library
                .history()
                .plan_deliveries(at.account, lagging_open_ms)
                .unwrap(),
            0
        );
    }
}

#[test]
fn a_play_sent_once_is_not_sent_again_at_a_second_that_has_gone_out_of_bounds() {
    const TOO_OLD: &str = "its play is too old for Last.fm to take";
    const BEFORE: &str = "its play is from before scrobbling was turned on";
    // An hour past the bound, and half a second, within the second it was
    // sent at. Its play is inside both.
    for (past, why) in [
        (HOUR, TOO_OLD),
        (HOUR, BEFORE),
        (500, TOO_OLD),
        (500, BEFORE),
        (0, ""),
    ] {
        let at = rig();
        at.sql(
            "DROP TRIGGER device_object_ends_once; UPDATE device_object SET written_at_ms = 1"
                .into(),
        );
        let ended = T0 - 6 * HOUR;
        let played = ended - 240_000;
        // Unchecked read (as Rockbox produces) so changing the zone period
        // shifts the play without contradicting a live clock reading.
        at.read_by(at.target, &line(ended, 240_000, KITES), None);
        assert_eq!(at.plan(), 1);
        let [due] = at.due().try_into().unwrap();
        at.library
            .history()
            .settle_deliveries(vec![(
                due.delivery,
                Settled::Later {
                    detail: "unanswered".to_owned(),
                    at_ms: T0,
                },
            )])
            .unwrap();
        // The player's clock turns out to be New York's: the play was five
        // hours later than it was sent as.
        let listener = at.library.history().default_listener().unwrap().unwrap();
        at.library
            .history()
            .set_zone_periods(
                request(),
                listener,
                None,
                vec![crate::ZonePeriodRow {
                    zone_name: "America/New_York".to_owned(),
                    from_ms: None,
                    to_ms: None,
                }],
                |_| String::new(),
            )
            .unwrap();
        assert_eq!(
            at.plays(),
            [format!("{} 1 device_wall listened", played + 5 * HOUR)]
        );
        let mut from_ms = 0;
        match why {
            TOO_OLD => at.clock.set(played + SEND_WITHIN_MS + past),
            BEFORE => from_ms = played + past,
            _ => from_ms = played,
        }
        let sent = at
            .library
            .history()
            .take_due_deliveries(at.account, from_ms, 50)
            .unwrap();
        if why.is_empty() {
            assert_eq!(sent[0].timestamp_s, played / 1000);
            continue;
        }
        assert!(sent.is_empty(), "{why}");
        assert_eq!(at.withdrawn(), [why], "{past}");
    }
}

#[test]
fn a_play_set_aside_is_not_said_to_be_on_its_way_and_a_merged_records_cover_is_shown() {
    let exclude = |at: &Rig| {
        let scoped = request().scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
        at.library
            .write(scoped, |write| {
                let line: i64 = write.connection().query_row(
                    "SELECT id FROM history_observation WHERE kind = 'device_log'",
                    [],
                    |row| row.get(0),
                )?;
                ritornel_history::test_helpers::exclude(
                    write,
                    &[line],
                    "not mine",
                    None,
                    PlayRule::CURRENT,
                )?;
                Ok(String::new())
            })
            .unwrap();
    };
    for queued in [false, true] {
        let at = rig();
        at.read(&line(T0 - HOUR, 240_000, KITES));
        if queued {
            at.plan();
        }
        assert_eq!(at.deliveries(), [DeviceDelivery::Pending]);
        exclude(&at);
        assert_eq!(at.deliveries(), [DeviceDelivery::Withdrawn]);
        assert_eq!((at.plan(), at.due().len()), (0, 0));
    }
    let at = rig();
    at.read(&line(T0 - HOUR, 240_000, KITES));
    let art = Id::from_bytes([0xc0; 16]);
    at.sql(format!(
        "INSERT INTO image (id, public_uuid, content_hash, mime_type, size_bytes, rev)
         VALUES (1, X'{}', randomblob(32), 'image/jpeg', 9, 1);
         INSERT INTO entity (id, kind, public_uuid, rev)
         VALUES (90, 'release', X'90909090909090909090909090909090', 1);
         INSERT INTO release (id, public_uuid, release_group_id, display_image_id, rev)
         SELECT 90, X'90909090909090909090909090909090', release_group_id, 1, 1
         FROM release LIMIT 1;
         INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
         SELECT id, 'release', 90, 1 FROM release WHERE id <> 90;",
        art.as_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    ));
    let (_, plays) = at
        .library
        .history()
        .device_plays(at.target, None, 0, 9)
        .unwrap();
    assert_eq!(plays[0].image_id, Some(Into::into(art)));
    // A device there is not is told from one with no plays.
    let nobody = Id::from_bytes([9; 16]);
    assert!(matches!(
        at.library.history().device_plays(nobody, None, 0, 9),
        Err(Error::NotFound(_))
    ));
    assert!(
        at.library
            .history()
            .device_play_counts(nobody, None)
            .is_err()
    );
}

#[test]
fn an_unbound_play_is_exported_by_the_file_its_line_was_of() {
    let at = rig();
    at.read(&line(T0 - HOUR, 240_000, KITES));
    at.sql("DELETE FROM placement WHERE source_item_id = 1".to_owned());
    at.library
        .history()
        .rebuild_history(request(), false, |_| String::new())
        .unwrap();
    assert_eq!(
        at.rows("SELECT count(*) FROM play_event WHERE recording_id IS NULL"),
        ["1"]
    );
    let into = crate::testing::Scratch::new();
    at.library.history().export_record(into.path(), T0).unwrap();
    let plays = std::fs::read_to_string(into.path().join("plays.csv")).unwrap();
    assert!(plays.contains("Paper Kites"), "{plays}");
}

#[test]
fn a_zone_set_later_dates_the_plays_again_and_a_correction_moves_one_by_its_instant() {
    let at = || {
        let at = rig();
        at.read_by(
            at.target,
            &format!(
                "{}{}",
                line(T0 - 6 * HOUR, 240_000, KITES),
                line(T0 - HOUR, 240_000, LANTERN)
            ),
            None,
        );
        let listener = at.library.history().default_listener().unwrap().unwrap();
        // The player's clock is New York's, five hours behind: what it wrote
        // an hour ago by UTC would be later than the read.
        at.library
            .history()
            .set_zone_periods(
                request(),
                listener,
                None,
                vec![crate::ZonePeriodRow {
                    zone_name: "America/New_York".to_owned(),
                    from_ms: None,
                    to_ms: None,
                }],
                |_| String::new(),
            )
            .unwrap();
        assert_eq!(
            at.plays(),
            [
                format!("{} 1 device_wall listened", T0 - HOUR - 240_000),
                "- 1 none listened".to_owned()
            ]
        );
        at.stands();
        at
    };
    let window = |endpoint, from_ms, to_ms| crate::CorrectionTargets::Window {
        endpoint,
        from_ms,
        to_ms,
        source_item: None,
    };
    let around = |middle: i64| (Some(middle - HOUR / 2), Some(middle + HOUR / 2));
    for (targets, unbound) in [
        (None, 1),
        // As it is dated by UTC, and as its clock had it.
        (Some(around(T0 - HOUR)), 1),
        (Some(around(T0 - 6 * HOUR)), 0),
        // One that is not dated is only in a window with no ends.
        (Some((None, Some(T0))), 1),
        (Some((None, None)), 2),
    ] {
        let at = at();
        let (endpoint, key): (Id, Vec<u8>) = at
            .library
            .read(|connection| {
                Ok(connection.query_row(
                    "SELECT e.public_uuid, o.external_key FROM history_observation o
                     JOIN history_endpoint e ON e.id = o.endpoint_id
                     WHERE o.kind = 'device_log' ORDER BY o.id LIMIT 1",
                    [],
                    |row| Ok((Id::from_bytes(row.get(0)?), row.get(1)?)),
                )?)
            })
            .unwrap();
        let targets = match targets {
            None => crate::CorrectionTargets::Observations(vec![(endpoint, key)]),
            Some((from, to)) => window(endpoint, from, to),
        };
        at.library
            .history()
            .set_observation_recording(request(), targets, None, None, None)
            .unwrap();
        // What a rebuild and a scan find is the same.
        at.stands();
        let scoped = request().scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
        at.library
            .write(scoped, |write| {
                ritornel_history::test_helpers::rebind(write)?;
                Ok(String::new())
            })
            .unwrap();
        at.stands();
        assert_eq!(
            at.rows("SELECT count(*) FROM play_event WHERE recording_id IS NULL"),
            [unbound.to_string()]
        );
        // Nothing unbound, or undated, is sent.
        assert_eq!(at.plan(), usize::from(unbound == 0));
    }
}

#[test]
fn placement_split_regroups_corroborating_device_line() {
    let at = rig();
    let other = Id::from_bytes([0xd2; 16]);
    at.player(2, other, "other");
    at.write_file(2, 2, LANTERN, T0 - DAY);
    let (catalog_rev, recording, track): (i64, i64, i64) = at
        .library
        .read(|c| {
            Ok(c.query_row(
                "SELECT catalog_revision, recording_id, track_id FROM library_meta, placement
             WHERE source_item_id = 2",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        })
        .unwrap();
    at.sql(
        "UPDATE placement SET (recording_id, track_id) =
             (SELECT recording_id, track_id FROM placement WHERE source_item_id = 1)
             WHERE source_item_id = 2"
            .into(),
    );
    at.read_by(at.target, &line(T0 - HOUR, 240_000, KITES), None);
    at.read_by(other, &line(T0 - HOUR, 240_000, LANTERN), None);
    assert_eq!(at.counted(), 1);
    let split = at
        .library
        .commit_catalog_projection(request(), catalog_rev, Vec::new(), None, move |_, _| {
            Ok((
                (),
                ritornel_store::CatalogDurableDelta {
                    bindings: vec![ritornel_store::BindingRecord {
                        source_item_id: 2,
                        recording_id: recording,
                        effective_recording_id: recording,
                        appearance_id: Some(track),
                        release_id: None,
                        release_group_id: None,
                        method: "new",
                        needs_review: false,
                        across_albums: false,
                    }],
                    ..Default::default()
                },
            ))
        })
        .unwrap();
    assert_eq!(
        at.rows("SELECT history_input_revision FROM library_meta"),
        [split.written.revision.to_string()]
    );
    assert_eq!(at.counted(), 2);
    assert_eq!(
        at.rows("SELECT count(DISTINCT recording_id) FROM play_event WHERE counts"),
        ["2"]
    );
    at.stands();
}

#[test]
fn a_moved_files_corroborating_line_leaves_a_play_a_correction_holds() {
    let at = rig();
    let other = Id::from_bytes([0xd2; 16]);
    at.player(2, other, "other");
    at.write_file(2, 1, KITES, T0 - DAY);
    at.read_by(at.target, &line(T0 - HOUR, 240_000, KITES), None);
    at.read_by(other, &line(T0 - HOUR, 240_000, KITES), None);
    assert_eq!(at.plays().len(), 1);
    // The play's own line is bound to its song by a correction.
    let (endpoint, key, song, catalog_rev): (Id, Vec<u8>, Id, i64) = at
        .library
        .read(|c| {
            Ok(c.query_row(
                "SELECT e.public_uuid, o.external_key, r.public_uuid, m.catalog_revision
                 FROM play_event_observation x
                 JOIN history_observation o ON o.id = x.observation_id
                 JOIN history_endpoint e ON e.id = o.endpoint_id
                 JOIN play_event pe ON pe.id = x.play_event_id
                 JOIN recording r ON r.id = pe.recording_id, library_meta m
                 WHERE x.role = 'primary'",
                [],
                |r| {
                    let id = |at| r.get(at).map(Id::from_bytes);
                    Ok((id(0)?, r.get(1)?, id(2)?, r.get(3)?))
                },
            )?)
        })
        .unwrap();
    at.library
        .history()
        .set_observation_recording(
            request(),
            crate::CorrectionTargets::Observations(vec![(endpoint, key)]),
            Some(song),
            None,
            None,
        )
        .unwrap();
    // Both lines' file is placed on the other song: the other player's is
    // a play of its own.
    let (moved, track): (i64, i64) = at
        .library
        .read(|c| {
            let other = "SELECT recording_id, track_id FROM placement WHERE source_item_id = 2";
            Ok(c.query_row(other, [], |r| Ok((r.get(0)?, r.get(1)?)))?)
        })
        .unwrap();
    at.library
        .commit_catalog_projection(request(), catalog_rev, Vec::new(), None, move |_, _| {
            Ok((
                (),
                ritornel_store::CatalogDurableDelta {
                    bindings: vec![ritornel_store::BindingRecord {
                        source_item_id: 1,
                        recording_id: moved,
                        effective_recording_id: moved,
                        appearance_id: Some(track),
                        release_id: None,
                        release_group_id: None,
                        method: "new",
                        needs_review: false,
                        across_albums: false,
                    }],
                    ..Default::default()
                },
            ))
        })
        .unwrap();
    assert_eq!(at.plays().len(), 2);
    at.stands();
}

#[test]
fn one_play_in_two_players_logs_is_one_play_whatever_zones_they_are_read_in() {
    let other = Id::from_bytes([0xd2; 16]);
    let two = || {
        let at = rig();
        at.player(2, other, "another");
        at.write_file(2, 1, KITES, T0 - DAY);
        at
    };
    let read = |at: &Rig, target, log: &str, zone| {
        at.library
            .history()
            .ingest_device_log(
                &DeviceLogRead {
                    target,
                    log: "playback.log",
                    bytes: log.as_bytes(),
                    host: at.server,
                    clock: None,
                    host_zone: Some(zone),
                },
                &RockboxDriver::default(),
                &DeviceLogInventory::default(),
            )
            .unwrap();
        at.stands();
    };
    // One wall clock in two zones is two plays; one instant is one.
    let (utc, chicago) = ("Etc/UTC", "America/Chicago");
    for (theirs, plays) in [(T0 - 8 * HOUR, 2), (T0 - 14 * HOUR, 1)] {
        let at = two();
        read(&at, at.target, &line(T0 - 8 * HOUR, 240_000, KITES), utc);
        read(&at, other, &line(theirs, 240_000, KITES), chicago);
        assert_eq!(at.plays().len(), plays);
    }
    // Two that are alike, in both logs, are two plays, however they come.
    let one = line(T0 - 8 * HOUR, 240_000, KITES);
    let pair = format!("{one}{one}");
    let at = two();
    read(&at, at.target, &one, utc);
    read(&at, other, &one, utc);
    assert_eq!(at.plays().len(), 1);
    read(&at, other, &pair, utc);
    assert_eq!(at.plays().len(), 2);
    read(&at, at.target, &pair, utc);
    assert_eq!(at.plays().len(), 2);
}

#[test]
fn an_export_gives_a_line_with_what_its_play_is_derived_from() {
    let at = rig();
    at.read(&format!(
        "{}{}",
        line(T0 - HOUR, 240_000, KITES),
        line(T0 - HOUR, 240_000, "Music/theirs.mp3")
    ));
    let into = crate::testing::Scratch::new();
    at.library.history().export_record(into.path(), T0).unwrap();
    let text = std::fs::read_to_string(into.path().join("observations.jsonl")).unwrap();
    let lines: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .filter(|line: &serde_json::Value| line["kind"] == "device_log")
        .collect();
    let [matched, theirs] = lines.as_slice() else {
        panic!("{lines:?}");
    };
    let log = &matched["deviceLog"];
    // The device's wall clock, in seconds, read under the log's clock.
    assert_eq!(log["deviceEndedAtS"], (T0 - HOUR) / 1000);
    assert_eq!(log["logClock"], "local");
    assert_eq!(log["readAtMs"], T0);
    assert_eq!(log["clock"]["agreed"], true);
    assert_eq!(log["clock"]["hostZone"], "Etc/UTC");
    assert_eq!(log["file"]["path"], KITES);
    assert_eq!(log["file"]["writtenAtMs"], T0 - 24 * HOUR);
    assert_eq!(matched["record"]["path"], KITES);
    assert_eq!(theirs["deviceLog"].get("file"), None);
    assert_eq!(theirs["deviceLog"]["path"], "Music/theirs.mp3");
    assert_eq!(
        *matched,
        serde_json::json!({
            "capturedAtMs": 1_794_776_400_000_i64,
            "deviceLog": {
                "byteOffset": 0,
                "clock": {
                    "agreed": true,
                    "deviceClockAtMs": 1_794_776_402_000_i64,
                    "hostClockAtMs": 1_794_776_400_000_i64,
                    "hostZone": "Etc/UTC",
                },
                "deviceEndedAtS": 1_794_772_800,
                "file": {
                    "path": "Music/Moss Arcade/Tin Weather/01 Paper Kites.flac",
                    "trackId": "track_01a1e10280807eafb0b1b2b3b4b5b6b7",
                    "writtenAtMs": 1_794_690_000_000_i64,
                },
                "generation": 1,
                "hostServerId": "server_01a1e10280807021a223242526272829",
                "logClock": "local",
                "logName": "playback.log",
                "path": "Music/Moss Arcade/Tin Weather/01 Paper Kites.flac",
                "positionMs": 240_000,
                "possibleRepeat": false,
                "readAtMs": 1_794_776_400_000_i64,
                "trackDurationMs": 240_000,
            },
            "endpointId": "endpoint_01a1e102808072b3b4b5b6b7b8b9babb",
            "externalKey": "706c61796261636b2e6c6f670000000000000000010000000000000000",
            "item": {
                "itemKind": "file",
                "providerKey": "Moss Arcade/Tin Weather/01.flac",
                "sourceId": "source_01a1e1028080768788898a8b8c8d8e8f",
                "sourceItemId": "sourceitem_01a1e10280807ccd8ecfd0d1d2d3d4d5",
            },
            "kind": "device_log",
            "listenerId": "listener_01a1e10280807e5fa061626364656667",
            "localDate": "2026-11-15",
            "localHour": 20,
            "now": {
                "artist": "Moss Arcade",
                "recordingId": "recording_01a1e102808074a5a6a7a8a9aaabacad",
                "title": "Paper Kites",
            },
            "receivedAtMs": 1_794_776_400_000_i64,
            "record": {
                "byteOffset": 0,
                "deviceEndedAtS": 1_794_772_800,
                "generation": 1,
                "line": concat!(
                    "1794772800:240000:240000:",
                    "/<HDD0>/Music/Moss Arcade/Tin Weather/01 Paper Kites.flac"
                ),
                "logName": "playback.log",
                "order": 0,
                "path": "Music/Moss Arcade/Tin Weather/01 Paper Kites.flac",
                "positionMs": 240_000,
                "possibleRepeat": false,
                "trackDurationMs": 240_000,
            },
            "recordVersion": 1,
            "zoneBasis": "none",
        })
    );
}

#[test]
fn a_device_that_is_not_in_use_is_not_read() {
    let at = rig();
    at.forget(1);
    let read = DeviceLogRead {
        target: at.target,
        log: "playback.log",
        bytes: b"",
        host: at.server,
        clock: None,
        host_zone: None,
    };
    let driver = RockboxDriver::default();
    assert!(
        at.library
            .history()
            .ingest_device_log(&read, &driver, &DeviceLogInventory::default())
            .is_err()
    );
    let unknown = DeviceLogRead {
        target: Id::from_bytes([9; 16]),
        ..read
    };
    assert!(
        at.library
            .history()
            .ingest_device_log(&unknown, &driver, &DeviceLogInventory::default())
            .is_err()
    );
}

#[test]
fn a_utc_target_dates_directly_and_changing_log_clock_reevaluates_dates_and_clock_agreement() {
    // Player in America/New_York (UTC-5 in November). Its clock actually shows
    // New York local wall time (T0 - 5h), but log_clock starts as 'utc'.
    let at = rig();
    at.sql("UPDATE device SET log_clock = 'utc' WHERE id = 1".into());
    let local_end = T0 - 6 * HOUR;
    at.library
        .history()
        .ingest_device_log(
            &DeviceLogRead {
                target: at.target,
                log: "playback.log",
                bytes: line(local_end, 240_000, KITES).as_bytes(),
                host: at.server,
                clock: Some(ClockPair {
                    device_ms: T0 - 5 * HOUR,
                    host_ms: T0,
                }),
                host_zone: Some("America/New_York"),
            },
            &RockboxDriver::default(),
            &DeviceLogInventory::default(),
        )
        .unwrap();
    // Under 'utc', device_ms is 5h behind host_ms -> clock_wrong, not planned.
    assert_eq!(
        at.plays(),
        [format!("{} 1 device_wall listened", local_end - 240_000)]
    );
    assert_eq!(at.plan(), 0);
    assert_eq!(
        at.deliveries(),
        [DeviceDelivery::NotSent {
            why: DeviceNotSent::ClockWrong
        }]
    );
    at.stands();

    // Flipping log_clock to 'local' and rebuilding re-dates the play +5h and
    // makes the stored clock reading agree, unlocking delivery.
    at.sql("UPDATE device SET log_clock = 'local' WHERE id = 1".into());
    at.library
        .history()
        .rebuild_history(request(), false, |_| String::new())
        .unwrap();
    assert_eq!(
        at.plays(),
        [format!(
            "{} 1 device_wall listened",
            local_end + 5 * HOUR - 240_000
        )]
    );
    assert_eq!(at.deliveries(), [DeviceDelivery::Pending]);
    assert_eq!(at.plan(), 1);
    let [due] = at.due().try_into().unwrap();
    assert_eq!(due.timestamp_s, (local_end + 5 * HOUR - 240_000) / 1000);
    at.stands();
}

#[test]
fn forgotten_target_keeps_its_utc_clock_and_readding_creates_a_fresh_endpoint() {
    let at = rig();
    at.sql("UPDATE device SET log_clock = 'utc' WHERE id = 1".into());
    let wall_end = T0 - 6 * HOUR;
    let log = format!(
        "{}{}",
        line(wall_end, 240_000, KITES),
        line(wall_end, 240_000, "Music/unmatched.mp3")
    );
    at.library
        .history()
        .ingest_device_log(
            &DeviceLogRead {
                target: at.target,
                log: "playback.log",
                bytes: log.as_bytes(),
                host: at.server,
                clock: None,
                host_zone: Some("America/New_York"),
            },
            &RockboxDriver::default(),
            &DeviceLogInventory::default(),
        )
        .unwrap();
    at.forget(1);
    at.stands();

    // Export and rebuild keep 'utc' for the forgotten target's endpoint.
    let into = crate::testing::Scratch::new();
    at.library
        .history()
        .export_record(into.path(), T0 + 10_000)
        .unwrap();
    let text = std::fs::read_to_string(into.path().join("observations.jsonl")).unwrap();
    let exported: Vec<serde_json::Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .filter(|v: &serde_json::Value| v["kind"] == "device_log")
        .collect();
    assert_eq!(exported.len(), 2);
    for row in &exported {
        assert_eq!(row["deviceLog"]["logClock"], "utc");
    }

    // Re-adding a player on the same volume creates a fresh endpoint and does
    // not match Target 1's old files.
    let second = Id::from_bytes([0xd8; 16]);
    at.player(2, second, "serial");
    let done = at.read_by(second, &log, None);
    assert_eq!((done.lines, done.matched), (2, 0));
    assert_eq!(
        at.rows("SELECT count(*) FROM history_endpoint WHERE kind = 'device_log'"),
        ["2"]
    );
    at.stands();
}

#[test]
fn a_corroborating_line_reports_its_primary_plays_clock_status() {
    let at = rig();
    let other = Id::from_bytes([0xda; 16]);
    at.player(2, other, "other-serial");
    at.write_file(2, 1, KITES, T0 - DAY);
    let log = line(T0 - HOUR, 240_000, KITES);
    // Player 1 reads with a wrong clock -> primary observation blocks sending.
    at.read_by(
        at.target,
        &log,
        Some(ClockPair {
            device_ms: T0 + 2 * HOUR,
            host_ms: T0,
        }),
    );
    // Player 2 reads the same play with no clock -> corroborates Player 1's play.
    at.read_by(other, &log, None);
    assert_eq!(at.plays().len(), 1);
    assert_eq!(at.plan(), 0);
    let sending = Some(SendingTo {
        account: at.account,
        from_ms: 0,
    });
    let (_, plays) = at
        .library
        .history()
        .device_plays(other, sending, 0, 10)
        .unwrap();
    assert_eq!(plays.len(), 1);
    assert_eq!(
        plays[0].delivery,
        DeviceDelivery::NotSent {
            why: DeviceNotSent::ClockWrong
        }
    );
    at.stands();
}

#[test]
fn unchanged_read_between_path_replacement_and_undated_line_survives_rebuild() {
    let at = rig();
    // Read 1 at T0 brings in a dated play of KITES (Track 1).
    let first = line(T0 - HOUR, 240_000, KITES);
    let done = at.read_by(at.target, &first, None);
    assert_eq!((done.lines, done.matched), (1, 1));

    // Track 2 replaces Track 1 at KITES at T0 + 1h, then an unchanged read at
    // T0 + 2h advances last_read_at_ms without inserting a device_log_read row.
    at.end_file(KITES, T0 + HOUR);
    at.write_file(1, 2, KITES, T0 + HOUR);
    at.clock.set(T0 + 2 * HOUR);
    let unchanged = at.read_by(at.target, &first, None);
    assert_eq!((unchanged.lines, unchanged.matched), (0, 0));

    // At T0 + 3h, an undated line (epoch 0 / bogus clock) arrives at KITES.
    // Because the match is decided once at ingest and stored directly on
    // its observation, both ingest and a full rebuild keep Track 2.
    at.clock.set(T0 + 3 * HOUR);
    let both = format!("{first}{}", line(0, 240_000, KITES));
    let done = at.read_by(at.target, &both, None);
    assert_eq!((done.lines, done.matched), (1, 1));
    assert_eq!(at.plays().len(), 2);
    at.stands();
    assert_eq!(at.plays().len(), 2);
}

#[test]
fn single_overlapping_lifetime_matches_even_with_wrong_clock_and_redates_on_clock_flip() {
    let at = rig();
    // Track 1 is the only lifetime at KITES. Target starts as 'local' in
    // America/New_York (UTC-5), while the device actually wrote UTC wall time
    // T0 - 1h. Under 'local' that reads as T0 + 4h (> read_at_ms T0), so it is
    // out of bounds at ingest — yet because Track 1 is the unique overlapping
    // lifetime, it still matches immediately as undated and dates cleanly once
    // log_clock flips to 'utc'.
    let utc_end = T0 - HOUR;
    at.library
        .history()
        .ingest_device_log(
            &DeviceLogRead {
                target: at.target,
                log: "playback.log",
                bytes: line(utc_end, 240_000, KITES).as_bytes(),
                host: at.server,
                clock: None,
                host_zone: Some("America/New_York"),
            },
            &RockboxDriver::default(),
            &DeviceLogInventory::default(),
        )
        .unwrap();
    assert_eq!(at.plays(), ["- 1 none listened"]);
    assert_eq!(at.plan(), 0);
    at.stands();

    let scoped = request().scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
    at.library
        .write(scoped, |write| {
            write
                .connection()
                .execute("UPDATE device SET log_clock = 'utc' WHERE id = 1", [])?;
            let endpoint: i64 = write.connection().query_row(
                "SELECT endpoint_id FROM device WHERE id = 1",
                [],
                |row| row.get(0),
            )?;
            ritornel_history::rederive_endpoint_plays(write, endpoint)?;
            Ok(String::new())
        })
        .unwrap();
    assert_eq!(
        at.plays(),
        [format!("{} 1 device_wall listened", utc_end - 240_000)]
    );
    assert_eq!(at.plan(), 1);
    at.stands();
}

#[test]
fn baseline_archives_raw_bytes_including_partial_line_even_with_read_plays_off() {
    let at = rig();
    at.sql("UPDATE device SET read_plays = 0 WHERE id = 1".into());
    // End epoch 1 and open epoch 2, baselining a pre-existing foreign log that
    // ends with an unterminated partial line.
    at.sql(format!(
        "UPDATE device_object SET ended_at_ms = {T0}, end_reason = 'epoch_ended'
          WHERE device_id = 1 AND ended_at_ms IS NULL;
         UPDATE device_epoch SET ended_at_ms = {T0} WHERE id = 1;
         INSERT INTO device_epoch (id, device_id, number, root_uuid, started_at_ms, rev)
         VALUES (2, 1, 2, randomblob(16), {T0}, 2);"
    ));
    let foreign_whole = line(T0 - 2 * HOUR, 240_000, KITES);
    let partial_prefix = format!("{}:240000:240000:/<HDD0>/", wall(T0 - HOUR));
    let baseline = format!("{foreign_whole}{partial_prefix}");
    at.library
        .history()
        .baseline_device_log(&DeviceLogRead {
            target: at.target,
            log: "playback.log",
            bytes: baseline.as_bytes(),
            host: at.server,
            clock: None,
            host_zone: Some("Etc/UTC"),
        })
        .unwrap();
    // Baseline creates zero observations and does not stamp last_read_at_ms
    // while read_plays is off.
    assert_eq!(at.rows("SELECT count(*) FROM history_observation"), ["0"]);
    assert_eq!(
        at.rows("SELECT last_read_at_ms FROM device WHERE id = 1"),
        ["-"]
    );

    // Enable read_plays and write Track 2 at KITES in epoch 2.
    at.sql("UPDATE device SET read_plays = 1 WHERE id = 1".into());
    at.sql(format!(
        "INSERT INTO device_object
           (device_id, epoch_id, track_id, source_item_id, source_revision_id,
            object_key, projection_key, size_bytes, sampled_hash, file_hash, written_at_ms, rev)
         SELECT 1, 2, a.track_id, a.source_item_id, si.current_revision_id,
                '{KITES}', zeroblob(32), 9, zeroblob(32), zeroblob(32), {}, 2
         FROM placement a JOIN source_item si ON si.id = a.source_item_id
         WHERE a.source_item_id = 2",
        T0 + MINUTE
    ));

    // Reading the same unterminated baseline again does nothing and does not
    // start a new generation.
    at.clock.set(T0 + 2 * MINUTE);
    let same = at.read_by(at.target, &baseline, None);
    assert_eq!(same, DeviceLogIngested::default());
    assert_eq!(
        at.rows("SELECT max(generation) FROM device_read WHERE kind = 'device_log'"),
        ["1"]
    );

    // Completing the pre-adoption partial line and appending a genuine new
    // epoch-2 play must skip both pre-adoption lines (offset < from) and
    // ingest ONLY the genuine new play.
    at.clock.set(T0 + HOUR);
    let genuine = line(T0 + 30 * MINUTE, 240_000, KITES);
    let extended = format!("{baseline}{KITES}\n{genuine}");
    let done = at.read_by(at.target, &extended, None);
    assert_eq!((done.lines, done.matched), (1, 1));
    assert_eq!(
        at.rows("SELECT source_item_id, event_at_ms FROM play_event"),
        [format!("2 {}", T0 + 30 * MINUTE - 240_000)]
    );
    at.stands();
}

const ROCKBOX: &str = "playback.log";
const PODBOX: &str = "library/user/playback.log";
const PODBOX_1: &str = "library/user/playback_0001.log";

impl Rig {
    /// Reads these logs of the player now, at one attach: what is kept of all
    /// of them, as lines, copies and possible repeats.
    fn attach(&self, logs: &[(&str, &str)]) -> (u64, u64, u64) {
        let reads: Vec<DeviceLogRead<'_>> = logs
            .iter()
            .map(|(name, log)| DeviceLogRead {
                target: self.target,
                log: name,
                bytes: log.as_bytes(),
                host: self.server,
                clock: None,
                host_zone: Some("Etc/UTC"),
            })
            .collect();
        let done = self
            .library
            .history()
            .ingest_device_logs(
                &reads,
                &RockboxDriver::default(),
                &DeviceLogInventory::default(),
            )
            .unwrap();
        assert_eq!(done.len(), logs.len());
        let sum = |of: fn(&DeviceLogIngested) -> u64| done.iter().map(of).sum();
        (
            sum(|done| done.lines),
            sum(|done| done.copies),
            sum(|done| done.possible_repeats),
        )
    }

    fn counted(&self) -> usize {
        self.plays()
            .iter()
            .filter(|play| play.split(' ').nth(1) == Some("1"))
            .count()
    }
}

#[test]
fn a_players_plays_are_kept_once_across_a_change_of_firmware_both_ways() {
    // The second with an RTC that is not set, so that no time tells a copy
    // from a second play.
    let first = line(T0 - HOUR, 240_000, KITES);
    let unset = line(946_685_416_000, 240_000, LANTERN);
    let opening = format!("# Started\n{first}{unset}");
    let at_hour = |n: i64, path: &str| line(T0 + n * HOUR, 240_000, path);

    // Rockbox, then PodBox, which moves the log and adds to it.
    let at = rig();
    assert_eq!(at.attach(&[(ROCKBOX, &opening)]), (2, 0, 0));
    at.clock.set(T0 + 2 * HOUR);
    let moved = format!("{opening}{}", at_hour(1, KITES));
    for (n, kept) in [(2, 1), (2, 0), (3, 0)] {
        at.clock.set(T0 + n * HOUR);
        assert_eq!(at.attach(&[(PODBOX, &moved)]), (kept, 0, 0));
    }
    assert_eq!(at.counted(), 3);
    // Then Rockbox again, which starts a log of its own beside it.
    let own = format!("# Started again\n{}", at_hour(4, LANTERN));
    at.clock.set(T0 + 5 * HOUR);
    assert_eq!(at.attach(&[(ROCKBOX, &own), (PODBOX, &moved)]), (1, 0, 0));
    assert_eq!(at.attach(&[(ROCKBOX, &own), (PODBOX, &moved)]), (0, 0, 0));
    // And PodBox again, which keeps both and adds to its own.
    let more = format!("{moved}{}", at_hour(6, KITES));
    at.clock.set(T0 + 7 * HOUR);
    for kept in [1, 0, 0] {
        assert_eq!(at.attach(&[(ROCKBOX, &own), (PODBOX, &more)]), (kept, 0, 0));
    }
    // And Rockbox, which adds to its.
    let own = format!("{own}{}", at_hour(8, LANTERN));
    at.clock.set(T0 + 9 * HOUR);
    for kept in [1, 0, 0] {
        assert_eq!(at.attach(&[(ROCKBOX, &own), (PODBOX, &more)]), (kept, 0, 0));
    }
    assert_eq!(at.counted(), 6);
    assert_eq!(at.plan(), 5, "the one with no time is not sent");
    at.stands();
}

#[test]
fn a_log_closed_as_it_grew_is_kept_once_with_what_it_held_unread() {
    let at = rig();
    let unset = line(946_685_416_000, 240_000, LANTERN);
    let live = format!("# Started\n{unset}{}", line(T0 - HOUR, 240_000, KITES));
    assert_eq!(at.attach(&[(PODBOX, &live)]), (2, 0, 0));
    // It grew, was closed under a number, and another was begun.
    let closed = format!("{live}{}", line(T0 + HOUR, 240_000, KITES));
    let begun = format!("# Started\n{}", line(T0 + 2 * HOUR, 240_000, LANTERN));
    at.clock.set(T0 + 3 * HOUR);
    for kept in [2, 0, 0] {
        assert_eq!(
            at.attach(&[(PODBOX_1, &closed), (PODBOX, &begun)]),
            (kept, 0, 0)
        );
    }
    let begun = format!("{begun}{}", line(T0 + 4 * HOUR, 240_000, KITES));
    at.clock.set(T0 + 5 * HOUR);
    for kept in [1, 0] {
        assert_eq!(
            at.attach(&[(PODBOX_1, &closed), (PODBOX, &begun)]),
            (kept, 0, 0)
        );
    }
    assert_eq!(at.counted(), 5);
    at.stands();
}

#[test]
fn a_line_two_logs_hold_is_one_play() {
    let at = rig();
    let shared = line(T0 - HOUR, 240_000, KITES);
    let rockbox = format!("# one\n{shared}");
    let podbox = format!("# two\n{shared}{}", line(T0 - HOUR / 2, 240_000, LANTERN));
    assert_eq!(
        at.attach(&[(ROCKBOX, &rockbox), (PODBOX, &podbox)]),
        (2, 1, 0)
    );
    assert_eq!(
        at.attach(&[(ROCKBOX, &rockbox), (PODBOX, &podbox)]),
        (0, 0, 0)
    );
    assert_eq!(at.counted(), 2);
    at.stands();
}

#[test]
fn what_a_log_first_seen_later_holds_counts_only_where_its_time_says_it_is_new() {
    let at = rig();
    assert_eq!(
        at.attach(&[(ROCKBOX, &line(T0 - HOUR, 240_000, KITES))]),
        (1, 0, 0)
    );
    // A log this build did not read before: plays from before the player's
    // files were written, one with no time, and one since.
    let podbox = format!(
        "{}{}{}",
        line(T0 - 30 * DAY, 240_000, KITES),
        line(946_685_416_000, 240_000, LANTERN),
        line(T0 - HOUR / 2, 240_000, LANTERN),
    );
    let rockbox = line(T0 - HOUR, 240_000, KITES);
    at.clock.set(T0 + HOUR);
    for kept in [(3, 0, 2), (0, 0, 0)] {
        assert_eq!(at.attach(&[(ROCKBOX, &rockbox), (PODBOX, &podbox)]), kept);
    }
    assert_eq!(at.counted(), 2);
    assert_eq!(at.plan(), 2);
    at.stands();
}

#[test]
fn every_log_of_a_read_is_new_since_the_read_before_it() {
    let at = rig();
    let opening = line(T0 - HOUR, 240_000, KITES);
    let own = line(T0 - 2 * HOUR, 240_000, KITES);
    at.attach(&[(ROCKBOX, &opening), (PODBOX, &own)]);
    // A file that was played, with a clock that says nothing, and is gone:
    // its lines are of it in whichever log they are.
    at.clock.set(T0 + HOUR);
    at.end_file(LANTERN, T0 + HOUR);
    at.clock.set(T0 + 2 * HOUR);
    let unset = |s: i64| line(946_685_416_000 + s * 1_000, 240_000, LANTERN);
    let opening = format!("{opening}{}", unset(1));
    let own = format!("{own}{}", unset(2));
    assert_eq!(at.attach(&[(ROCKBOX, &opening), (PODBOX, &own)]), (2, 0, 0));
    assert_eq!(
        at.rows(
            "SELECT count(*) FROM history_observation
             WHERE kind = 'device_log' AND device_object_id IS NOT NULL"
        ),
        ["4"]
    );
    at.stands();
}

#[test]
fn a_log_found_with_nothing_in_it_holds_what_is_new_next() {
    let unset = |s: i64, path: &str| line(946_685_416_000 + s * 1_000, 240_000, path);
    let full = line(T0 - HOUR, 240_000, KITES);
    for empty in ["", "94668"] {
        // Whichever of the two it is, and so whichever is read first.
        for names in [[ROCKBOX, PODBOX], [PODBOX, ROCKBOX]] {
            for full_first in [true, false] {
                let logs = |with: &str| {
                    let (mut one, mut two) = (full.clone(), with.to_owned());
                    if !full_first {
                        std::mem::swap(&mut one, &mut two);
                    }
                    [(names[0], one), (names[1], two)]
                };
                let at = rig();
                let attach = |with: &str| {
                    let logs = logs(with);
                    at.attach(&[(logs[0].0, &logs[0].1), (logs[1].0, &logs[1].1)])
                };
                assert_eq!(attach(empty), (1, 0, 0));
                assert_eq!(attach(empty), (0, 0, 0));
                assert_eq!(
                    at.rows("SELECT count(*) FROM device_read WHERE kind = 'device_log'"),
                    ["2"],
                    "it is recorded once"
                );
                // A play with a clock that is not set, added since.
                at.clock.set(T0 + HOUR);
                let added = format!("{empty}# Started\n{}", unset(1, LANTERN));
                assert_eq!(attach(&added), (1, 0, 0));
                assert_eq!(attach(&added), (0, 0, 0));
                assert_eq!(at.counted(), 2);
                at.stands();
            }
        }
    }
    // With nothing in any of them there is nothing to tell them by.
    let at = rig();
    assert_eq!(at.attach(&[(ROCKBOX, ""), (PODBOX, "")]), (0, 0, 0));
    assert_eq!(
        at.rows("SELECT count(*) FROM device_read WHERE kind = 'device_log'"),
        ["0"]
    );
    at.clock.set(T0 + HOUR);
    assert_eq!(
        at.attach(&[(ROCKBOX, ""), (PODBOX, &unset(1, KITES))]),
        (1, 0, 0)
    );
    assert_eq!(at.counted(), 1);
}

#[test]
fn a_log_found_empty_to_which_anothers_lines_came_is_that_one() {
    let at = rig();
    let held = format!("# Started\n{}", line(946_685_416_000, 240_000, KITES));
    assert_eq!(at.attach(&[(ROCKBOX, &held), (PODBOX, "")]), (1, 0, 0));
    let moved = format!("{held}{}", line(T0 + HOUR, 240_000, LANTERN));
    at.clock.set(T0 + 2 * HOUR);
    for kept in [1, 0] {
        assert_eq!(at.attach(&[(PODBOX, &moved)]), (kept, 0, 0));
    }
    assert_eq!(at.counted(), 2);
    at.stands();
}

#[test]
fn sql_vs_domain_scrobble_eligibility_parity() {
    use ritornel_domain::history::{
        ClockBasis, DeviceClockCheck, DeviceReadClock, EvidenceClass, LogClock, ScrobbleClockScope,
        ScrobbleEligibilityInput, device_read_clock_check, scrobble_eligibility,
    };
    use ritornel_domain::key::ListenerKey;

    let at = rig();
    // Add a second player with scrobbling off and a third with a wrong clock.
    let no_scrobble = Id::from_bytes([0xd2; 16]);
    let wrong_clock = Id::from_bytes([0xd3; 16]);
    at.player(2, no_scrobble, "no-scrobble");
    at.player(3, wrong_clock, "wrong-clock");
    at.sql(
        "UPDATE device SET scrobble_plays = 0 WHERE id = 2;
         UPDATE device SET scrobble_plays = 1 WHERE id IN (1, 3);"
            .into(),
    );
    at.write_file(2, 1, KITES, T0 - DAY);
    at.write_file(3, 2, LANTERN, T0 - DAY);

    // 1) Eligible device_wall (clock agreed, scrobble_plays = 1)
    at.read(&line(T0 - HOUR, 240_000, KITES));
    // 2) Ineligible device_wall (scrobble_plays = 0)
    at.read_by(
        no_scrobble,
        &line(T0 - 50 * MINUTE, 240_000, KITES),
        Some(ClockPair {
            device_ms: T0,
            host_ms: T0,
        }),
    );
    // 3) Ineligible device_wall (clock disagreed by 1 hour)
    at.read_by(
        wrong_clock,
        &line(T0 - 40 * MINUTE, 240_000, LANTERN),
        Some(ClockPair {
            device_ms: T0 + HOUR,
            host_ms: T0,
        }),
    );
    // 4) Excluded device_wall play
    let excl_obs = at.read(&line(T0 - 30 * MINUTE, 240_000, LANTERN)).lines;
    assert_eq!(excl_obs, 1);
    let scoped = request().scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
    at.library
        .write(scoped, |write| {
            let obs_id: i64 = write.connection().query_row(
                "SELECT id FROM history_observation ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )?;
            ritornel_history::test_helpers::exclude(
                write,
                &[obs_id],
                "test",
                None,
                PlayRule::CURRENT,
            )?;
            Ok(String::new())
        })
        .unwrap();
    // 5) Server-wall listen (`hub_age` disabled by mismatched boot) and `hub_age` listen
    let (server_item, source_revision, track_ms): (Id, i64, i64) = at
        .library
        .read(|db| {
            Ok(db.query_row(
                "SELECT si.public_uuid, si.current_revision_id, t.display_duration_ms
                 FROM placement a
                 JOIN source_item si ON si.id = a.source_item_id
                 JOIN track t ON t.id = a.track_id
                 WHERE a.source_item_id = 1",
                [],
                |row| Ok((Id::from_bytes(row.get(0)?), row.get(1)?, row.get(2)?)),
            )?)
        })
        .unwrap();
    let listener: Id = at
        .library
        .read(|db| {
            Ok(Id::from_bytes(db.query_row(
                "SELECT public_uuid FROM listener ORDER BY id LIMIT 1",
                [],
                |row| row.get(0),
            )?))
        })
        .unwrap();
    let with_stamps = |record, sent_boot| {
        (
            record,
            crate::SendStamps {
                sent_at_ms: T0 - 15 * MINUTE,
                sent_mono_ms: 500_000,
                sent_boot,
            },
        )
    };
    let make_listen = |n: u8, started_mono_ms: i64, sent_boot: Id| {
        with_stamps(
            ritornel_store::history_record::ListenRecord {
                record_version: ritornel_store::history_record::LISTEN_RECORD_VERSION,
                observation_id: Id::from_bytes([n; 16]).into(),
                played_on_server_id: at.server.into(),
                actor_session_id: None,
                listener_id: listener.into(),
                source_item_id: server_item.into(),
                source_revision_number: source_revision,
                track_id: Id::from_bytes([0x01; 16]).into(),
                audio_asset_id: Id::from_bytes([0x02; 16]).into(),
                copy_kind: "master".to_owned(),
                started_at_ms: T0 - 20 * MINUTE,
                zone_name: None,
                ended_at_ms: T0 - 20 * MINUTE + 240_000,
                started_mono_ms,
                ended_mono_ms: Some(started_mono_ms + 240_000),
                handoff_mono_ms: None,
                boot_id: Id::from_bytes([0xb1; 16]).into(),
                start_reason: "user_pick".to_owned(),
                continues_observation_id: None,
                start_position_ms: 0,
                end_position_ms: 240_000,
                max_position_ms: 240_000,
                track_duration_ms: track_ms,
                played_ms: 240_000,
                heard_ranges: vec![[0, 240_000]],
                heard_ranges_approximate: false,
                seek_count: 0,
                pause_count: 0,
                end_reason: "finished".to_owned(),
                context_kind: "manual".to_owned(),
                context_id: None,
                shuffle: false,
                player_id: None,
                hardware_kind: None,
                via: None,
                output_name: None,
                platform: None,
            },
            sent_boot,
        )
    };
    let (hub_age_rec, hub_age_stamps) = make_listen(0xe1, 100_000, Id::from_bytes([0xb1; 16]));
    let (wall_rec, wall_stamps) = make_listen(0xe2, 100_000, Id::from_bytes([0xb2; 16]));
    at.library
        .history()
        .ingest(Observations::Listen {
            record: &hub_age_rec,
            stamps: hub_age_stamps,
        })
        .unwrap();
    at.library
        .history()
        .ingest(Observations::Listen {
            record: &wall_rec,
            stamps: wall_stamps,
        })
        .unwrap();
    // 6) Standalone foreign import (`is_ours = 0`)
    at.scrobbled(T0 - 10 * MINUTE, "Another Song");

    let planned = at.plan();
    assert_eq!(planned, 2);

    // Verify 100% SQL-vs-domain parity across every play_event row and assert
    // the exact planned play set.
    let (domain_ok_plays, sql_delivered_plays, mismatches) = at
        .library
        .read(|db| {
            let periods = ritornel_history::zone_periods(db)?;
            let mut stmt = db.prepare(
                "SELECT pe.id, pe.is_ours, pe.counts, pe.excluded, pe.evidence_class,
                        pe.recording_id IS NOT NULL,
                        coalesce(ta.display_title, r.display_title) IS NOT NULL
                          AND ac.display_text IS NOT NULL,
                        pe.event_at_ms, pe.clock_basis, pe.listener_id,
                        coalesce(t.setup = 'ready' AND t.read_plays = 1
                                 AND t.scrobble_plays = 1, 0),
                        t.setup IS NOT NULL,
                        dr.device_clock_at_ms, dr.host_clock_at_ms,
                        coalesce(dr.host_zone, o.host_zone), t.log_clock,
                        EXISTS (SELECT 1 FROM history_delivery d
                                WHERE d.observation_id = peo.observation_id)
                 FROM play_event pe
                 JOIN play_event_observation peo
                   ON peo.play_event_id = pe.id AND peo.role = 'primary'
                 JOIN history_observation o ON o.id = peo.observation_id
                 LEFT JOIN device_read dr ON dr.id = o.device_read_id AND dr.kind = 'device_log'
                 LEFT JOIN device t ON t.endpoint_id = o.endpoint_id AND t.setup = 'ready'
                 LEFT JOIN recording r ON r.id = pe.recording_id
                 LEFT JOIN track ta ON ta.id = pe.track_id
                 LEFT JOIN artist_credit ac
                   ON ac.id = coalesce(ta.display_artist_credit_id, r.display_artist_credit_id)
                 ORDER BY pe.id",
            )?;
            let rows = stmt.query_map([], |row| {
                let id: i64 = row.get(0)?;
                let is_ours: bool = row.get(1)?;
                let counts: bool = row.get(2)?;
                let excluded: bool = row.get(3)?;
                let evidence: String = row.get(4)?;
                let has_recording: bool = row.get(5)?;
                let has_names: bool = row.get(6)?;
                let event_at_ms: Option<i64> = row.get(7)?;
                let clock_basis_str: String = row.get(8)?;
                let listener_id: i64 = row.get(9)?;
                let device_scrobbles: bool = row.get(10)?;
                let target_ready: bool = row.get(11)?;
                let dev_ms: Option<i64> = row.get(12)?;
                let host_ms: Option<i64> = row.get(13)?;
                let host_zone: Option<String> = row.get(14)?;
                let log_clock_str: Option<String> = row.get(15)?;
                let has_delivery: bool = row.get(16)?;

                let clock_basis = ClockBasis::parse(&clock_basis_str).unwrap_or(ClockBasis::None);
                let device_clock = if clock_basis == ClockBasis::DeviceWall {
                    if !target_ready {
                        DeviceClockCheck::Wrong
                    } else {
                        let lc = log_clock_str
                            .as_deref()
                            .and_then(LogClock::parse)
                            .unwrap_or(LogClock::Local);
                        device_read_clock_check(
                            DeviceReadClock {
                                listener: ListenerKey::from_raw(listener_id),
                                log_clock: lc,
                                read_clock: dev_ms.zip(host_ms),
                                host_zone: host_zone.as_deref(),
                            },
                            &periods,
                        )
                    }
                } else {
                    DeviceClockCheck::Ok
                };
                let domain_ok = scrobble_eligibility(
                    &ScrobbleEligibilityInput {
                        is_ours,
                        counts,
                        excluded,
                        evidence_class: EvidenceClass::parse(&evidence)
                            .unwrap_or(EvidenceClass::Manual),
                        has_recording,
                        has_artist_and_title: has_names,
                        event_at_ms,
                        clock_basis,
                        device_scrobbles,
                        device_clock,
                    },
                    ScrobbleClockScope::Trusted,
                )
                .is_ok();
                Ok((id, domain_ok, has_delivery))
            })?;
            let mut domain_ok = Vec::new();
            let mut sql_ok = Vec::new();
            let mut bad = Vec::new();
            for row in rows {
                let (id, d, s) = row?;
                if d {
                    domain_ok.push(id);
                }
                if s {
                    sql_ok.push(id);
                }
                if d != s {
                    bad.push((id, d, s));
                }
            }
            Ok((domain_ok, sql_ok, bad))
        })
        .unwrap();
    assert_eq!(mismatches, Vec::<(i64, bool, bool)>::new());
    assert_eq!(domain_ok_plays, sql_delivered_plays);
    assert_eq!(sql_delivered_plays.len(), 2);
}

#[test]
fn placement_split_regroups_when_corroborating_repeat_pinned_and_primary_moves() {
    let at = rig();
    let other = Id::from_bytes([0xd2; 16]);
    at.player(2, other, "other");
    at.write_file(2, 2, LANTERN, T0 - DAY);
    let (catalog_rev, recording2, track2, item1_rec, item1_track): (i64, i64, i64, Id, Id) = at
        .library
        .read(|c| {
            Ok(c.query_row(
                "SELECT m.catalog_revision, p2.recording_id, p2.track_id, r1.public_uuid,
                        ta1.public_uuid
                 FROM library_meta m, placement p2, placement p1
                 JOIN recording r1 ON r1.id = p1.recording_id
                 JOIN track ta1 ON ta1.id = p1.track_id
                 WHERE p2.source_item_id = 2 AND p1.source_item_id = 1",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        Id::from_bytes(r.get(3)?),
                        Id::from_bytes(r.get(4)?),
                    ))
                },
            )?)
        })
        .unwrap();
    at.sql(
        "UPDATE placement SET (recording_id, track_id) =
             (SELECT recording_id, track_id FROM placement WHERE source_item_id = 1)
             WHERE source_item_id = 2"
            .into(),
    );
    at.read_by(at.target, &line(T0 - HOUR, 240_000, KITES), None);
    at.read_by(other, &line(T0 - HOUR, 240_000, LANTERN), None);
    assert_eq!(at.counted(), 1);

    // Pin the corroborating `joined_by = 'repeat'` observation (on `other`) to
    // item 1's recording so only its recording is overridden.
    let (repeat_ep, repeat_key): (Id, Vec<u8>) = at
        .library
        .read(|c| {
            Ok(c.query_row(
                "SELECT e.public_uuid, o.external_key
                 FROM play_event_observation peo
                 JOIN history_observation o ON o.id = peo.observation_id
                 JOIN history_endpoint e ON e.id = o.endpoint_id
                 WHERE peo.joined_by = 'repeat'",
                [],
                |r| Ok((Id::from_bytes(r.get(0)?), r.get(1)?)),
            )?)
        })
        .unwrap();
    at.library
        .history()
        .set_observation_recording(
            request(),
            crate::CorrectionTargets::Observations(vec![(repeat_ep, repeat_key)]),
            Some(item1_rec),
            Some(item1_track),
            Some("pin repeat".to_owned()),
        )
        .unwrap();
    assert_eq!(at.counted(), 1);

    // Move item 1 (the PRIMARY observation) to `recording2`. The play must
    // split immediately into 2 plays and match a full rebuild!
    at.library
        .commit_catalog_projection(request(), catalog_rev, Vec::new(), None, move |_, _| {
            Ok((
                (),
                ritornel_store::CatalogDurableDelta {
                    bindings: vec![ritornel_store::BindingRecord {
                        source_item_id: 1,
                        recording_id: recording2,
                        effective_recording_id: recording2,
                        appearance_id: Some(track2),
                        release_id: None,
                        release_group_id: None,
                        method: "new",
                        needs_review: false,
                        across_albums: false,
                    }],
                    ..Default::default()
                },
            ))
        })
        .unwrap();
    assert_eq!(at.counted(), 2);
    assert_eq!(
        at.rows("SELECT count(DISTINCT recording_id) FROM play_event WHERE counts"),
        ["2"]
    );
    at.stands();
}

#[test]
fn placement_split_regroups_corroborating_device_line_with_active_override() {
    let at = rig();
    let other = Id::from_bytes([0xd2; 16]);
    at.player(2, other, "other");
    at.write_file(2, 2, LANTERN, T0 - DAY);
    let (catalog_rev, recording, track, item1_rec, item1_track): (i64, i64, i64, Id, Id) = at
        .library
        .read(|c| {
            Ok(c.query_row(
                "SELECT m.catalog_revision, p2.recording_id, p2.track_id, r1.public_uuid,
                        ta1.public_uuid
                 FROM library_meta m, placement p2, placement p1
                 JOIN recording r1 ON r1.id = p1.recording_id
                 JOIN track ta1 ON ta1.id = p1.track_id
                 WHERE p2.source_item_id = 2 AND p1.source_item_id = 1",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        Id::from_bytes(r.get(3)?),
                        Id::from_bytes(r.get(4)?),
                    ))
                },
            )?)
        })
        .unwrap();
    at.sql(
        "UPDATE placement SET (recording_id, track_id) =
             (SELECT recording_id, track_id FROM placement WHERE source_item_id = 1)
             WHERE source_item_id = 2"
            .into(),
    );
    at.read_by(at.target, &line(T0 - HOUR, 240_000, KITES), None);
    at.read_by(other, &line(T0 - HOUR, 240_000, LANTERN), None);
    // Add an unrelated active set_recording override so `stale_bindings` exercises the
    // override-aware path alongside placement split regrouping.
    at.read_by(at.target, &line(T0 - 2 * HOUR, 240_000, KITES), None);
    let (ep, ext_key): (Id, Vec<u8>) = at
        .library
        .read(|c| {
            Ok(c.query_row(
                "SELECT e.public_uuid, o.external_key FROM history_observation o
                 JOIN history_endpoint e ON e.id = o.endpoint_id
                 WHERE o.played_at_ms = ?1",
                [(T0 - 2 * HOUR) / 1000 * 1000],
                |r| Ok((Id::from_bytes(r.get(0)?), r.get(1)?)),
            )?)
        })
        .unwrap();
    at.library
        .history()
        .set_observation_recording(
            request(),
            crate::CorrectionTargets::Observations(vec![(ep, ext_key)]),
            Some(item1_rec),
            Some(item1_track),
            Some("keep override active".to_owned()),
        )
        .unwrap();
    assert_eq!(at.counted(), 2);

    at.library
        .commit_catalog_projection(request(), catalog_rev, Vec::new(), None, move |_, _| {
            Ok((
                (),
                ritornel_store::CatalogDurableDelta {
                    bindings: vec![ritornel_store::BindingRecord {
                        source_item_id: 2,
                        recording_id: recording,
                        effective_recording_id: recording,
                        appearance_id: Some(track),
                        release_id: None,
                        release_group_id: None,
                        method: "new",
                        needs_review: false,
                        across_albums: false,
                    }],
                    ..Default::default()
                },
            ))
        })
        .unwrap();
    assert_eq!(at.counted(), 3);
    assert_eq!(
        at.rows("SELECT count(DISTINCT recording_id) FROM play_event WHERE counts"),
        ["2"]
    );
    at.stands();
}

#[test]
fn delivery_store_fails_closed_while_history_rebuild_pending() {
    let at = rig();
    at.read(&line(T0 - HOUR, 240_000, KITES));
    assert_eq!(at.plan(), 1);
    let unknown = at.due();
    assert_eq!(unknown.len(), 1);
    at.library
        .history()
        .settle_deliveries(vec![(
            unknown[0].delivery,
            Settled::Unknown("timeout".to_owned()),
        )])
        .unwrap();
    at.read(&line(T0 - 30 * MINUTE, 240_000, LANTERN));

    let scoped = request().scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
    at.library
        .write(scoped, |write| {
            hold_sending(write.connection(), T0)?;
            write
                .connection()
                .execute("UPDATE library_meta SET history_rebuild_pending = 1", [])?;
            Ok(String::new())
        })
        .unwrap();

    assert!(matches!(
        at.library.history().plan_deliveries(at.account, 0),
        Err(Error::HistoryRebuilding)
    ));
    assert!(matches!(
        at.library.history().take_due_deliveries(at.account, 0, 50),
        Err(Error::HistoryRebuilding)
    ));
    assert!(matches!(
        at.library
            .history()
            .recheck_unknown_deliveries(at.account, None, Some(0), None),
        Err(Error::HistoryRebuilding)
    ));
    assert!(matches!(
        at.library.history().release_hold(at.account, FULL_READ),
        Err(Error::HistoryRebuilding)
    ));
    assert!(matches!(
        at.library.history().device_plays(at.target, None, 0, 10),
        Err(Error::HistoryRebuilding)
    ));
    // `devices.get` shows these beside a device's settings, so they never refuse.
    let counts = at.library.history().device_play_counts(at.target, None);
    assert_eq!(counts.unwrap().count, 2);
}

#[test]
fn echo_pinned_primary_line_moving_onto_another_device_line_regroups() {
    let at = rig();
    let other = Id::from_bytes([0xd3; 16]);
    at.player(2, other, "other");
    at.write_file(2, 2, LANTERN, T0 - DAY);
    at.sql(
        "INSERT INTO entity (id, kind, public_uuid, rev)
         VALUES (990, 'recording', X'09900990099009900990099009900990', 1);
         INSERT INTO recording (id, public_uuid, display_title, display_artist_credit_id, rev)
         SELECT 990, X'09900990099009900990099009900990', 'Echo Pin Target',
                display_artist_credit_id, 1
         FROM recording LIMIT 1;
         INSERT INTO entity (id, kind, public_uuid, rev)
         VALUES (991, 'track', X'09910991099109910991099109910991', 1);
         INSERT INTO track (id, public_uuid, recording_id, release_id, display_title,
                            display_artist_credit_id, display_disc_number,
                            display_track_number, display_duration_ms, display_added_at_ms, rev)
         SELECT 991, X'09910991099109910991099109910991', 990, release_id, 'Echo Pin Target',
                display_artist_credit_id, 1, 9, 240000, 1, 1
         FROM track LIMIT 1;"
            .into(),
    );

    let (catalog_rev, rec_b, track_b, rec_c, track_c): (i64, i64, i64, Id, Id) = at
        .library
        .read(|c| {
            Ok(c.query_row(
                "SELECT m.catalog_revision, p2.recording_id, p2.track_id, rc.public_uuid,
                        tc.public_uuid
                 FROM library_meta m, placement p2, recording rc, track tc
                 WHERE p2.source_item_id = 2 AND rc.id = 990 AND tc.id = 991",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        Id::from_bytes(r.get(3)?),
                        Id::from_bytes(r.get(4)?),
                    ))
                },
            )?)
        })
        .unwrap();

    at.read_by(at.target, &line(T0 - HOUR, 240_000, KITES), None);
    at.read_by(other, &line(T0 - HOUR, 240_000, LANTERN), None);
    assert_eq!(at.plan(), 2);
    for due in at.due() {
        at.library
            .history()
            .settle_deliveries(vec![(
                due.delivery,
                Settled::Accepted {
                    artist: due.artist,
                    title: due.title,
                },
            )])
            .unwrap();
    }
    at.scrobbled(T0 - HOUR - 240_000, "Paper Kites");

    // Pin line 1's play via its returned echo import to recording C.
    let (echo_ep, echo_key): (Id, Vec<u8>) = at
        .library
        .read(|c| {
            Ok(c.query_row(
                "SELECT e.public_uuid, o.external_key
                 FROM play_event_observation peo
                 JOIN history_observation o ON o.id = peo.observation_id
                 JOIN history_endpoint e ON e.id = o.endpoint_id
                 WHERE peo.joined_by = 'echo' LIMIT 1",
                [],
                |r| Ok((Id::from_bytes(r.get(0)?), r.get(1)?)),
            )?)
        })
        .unwrap();
    at.library
        .history()
        .set_observation_recording(
            request(),
            crate::CorrectionTargets::Observations(vec![(echo_ep, echo_key)]),
            Some(rec_c),
            Some(track_c),
            Some("pin echo to C".to_owned()),
        )
        .unwrap();
    assert_eq!(at.counted(), 2);

    // Move source_item 1's placement from A onto B: line 1 and line 2 must
    // regroup onto B before applying the echo override C, leaving 1 play.
    at.library
        .commit_catalog_projection(request(), catalog_rev, Vec::new(), None, move |_, _| {
            Ok((
                (),
                ritornel_store::CatalogDurableDelta {
                    bindings: vec![ritornel_store::BindingRecord {
                        source_item_id: 1,
                        recording_id: rec_b,
                        effective_recording_id: rec_b,
                        appearance_id: Some(track_b),
                        release_id: None,
                        release_group_id: None,
                        method: "new",
                        needs_review: false,
                        across_albums: false,
                    }],
                    ..Default::default()
                },
            ))
        })
        .unwrap();
    assert_eq!(at.counted(), 1);
    assert_eq!(
        at.rows("SELECT recording_id FROM play_event WHERE counts"),
        ["990"]
    );
    at.stands();
}

#[test]
fn devices_plays_matches_planner_when_bound_recording_lacks_artist_or_title() {
    let at = rig();
    at.sql(
        "UPDATE track SET display_artist_credit_id = NULL
         WHERE id = (SELECT track_id FROM placement WHERE source_item_id = 1);
         UPDATE recording SET display_artist_credit_id = NULL
         WHERE id = (SELECT recording_id FROM placement WHERE source_item_id = 1);"
            .into(),
    );
    at.read(&line(T0 - HOUR, 240_000, KITES));
    assert_eq!(at.plan(), 0);
    assert_eq!(
        at.deliveries(),
        [DeviceDelivery::NotSent {
            why: DeviceNotSent::Unmatched,
        }]
    );
    let counts = at
        .library
        .history()
        .device_play_counts(
            at.target,
            Some(crate::SendingTo {
                account: at.account,
                from_ms: 0,
            }),
        )
        .unwrap();
    assert_eq!(
        counts.deliveries,
        [ritornel_contract::DeviceDeliveryCount {
            delivery: DeviceDelivery::NotSent {
                why: DeviceNotSent::Unmatched,
            },
            count: 1,
        }]
    );
}

#[test]
fn echo_pinned_primary_with_overridden_recording_merged_onto_another_line_regroups() {
    let at = rig();
    let other = Id::from_bytes([0xd4; 16]);
    at.player(2, other, "other");
    at.write_file(2, 2, LANTERN, T0 - DAY);
    at.sql(
        "INSERT INTO entity (id, kind, public_uuid, rev)
         VALUES (990, 'recording', X'09900990099009900990099009900990', 1),
                (992, 'recording', X'09920992099209920992099209920992', 1);
         INSERT INTO recording (id, public_uuid, display_title, display_artist_credit_id, rev)
         SELECT 990, X'09900990099009900990099009900990', 'Echo Pin Target',
                display_artist_credit_id, 1
         FROM recording LIMIT 1;
         INSERT INTO recording (id, public_uuid, display_title, display_artist_credit_id, rev)
         SELECT 992, X'09920992099209920992099209920992', 'Line 1 Override X',
                display_artist_credit_id, 1
         FROM recording LIMIT 1;
         INSERT INTO entity (id, kind, public_uuid, rev)
         VALUES (991, 'track', X'09910991099109910991099109910991', 1);
         INSERT INTO track (id, public_uuid, recording_id, release_id, display_title,
                            display_artist_credit_id, display_disc_number,
                            display_track_number, display_duration_ms, display_added_at_ms, rev)
         SELECT 991, X'09910991099109910991099109910991', 990, release_id, 'Echo Pin Target',
                display_artist_credit_id, 1, 9, 240000, 1, 1
         FROM track LIMIT 1;"
            .into(),
    );

    let (rec_b, rec_c, track_c, rec_x): (i64, Id, Id, Id) = at
        .library
        .read(|c| {
            Ok(c.query_row(
                "SELECT p2.recording_id, rc.public_uuid, tc.public_uuid, rx.public_uuid
                 FROM placement p2, recording rc, track tc, recording rx
                 WHERE p2.source_item_id = 2 AND rc.id = 990 AND tc.id = 991 AND rx.id = 992",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        Id::from_bytes(r.get(1)?),
                        Id::from_bytes(r.get(2)?),
                        Id::from_bytes(r.get(3)?),
                    ))
                },
            )?)
        })
        .unwrap();

    at.read_by(at.target, &line(T0 - HOUR, 240_000, KITES), None);
    at.read_by(other, &line(T0 - HOUR, 240_000, LANTERN), None);
    assert_eq!(at.plan(), 2);
    for due in at.due() {
        at.library
            .history()
            .settle_deliveries(vec![(
                due.delivery,
                Settled::Accepted {
                    artist: due.artist,
                    title: due.title,
                },
            )])
            .unwrap();
    }
    at.scrobbled(T0 - HOUR - 240_000, "Paper Kites");

    let (line1_ep, line1_key, echo_ep, echo_key): (Id, Vec<u8>, Id, Vec<u8>) = at
        .library
        .read(|c| {
            let line1 = c.query_row(
                "SELECT e.public_uuid, o.external_key FROM history_observation o
                 JOIN history_endpoint e ON e.id = o.endpoint_id
                 WHERE o.source_item_id = 1 AND o.kind = 'device_log'",
                [],
                |r| Ok((Id::from_bytes(r.get(0)?), r.get(1)?)),
            )?;
            let echo = c.query_row(
                "SELECT e.public_uuid, o.external_key
                 FROM play_event_observation peo
                 JOIN history_observation o ON o.id = peo.observation_id
                 JOIN history_endpoint e ON e.id = o.endpoint_id
                 WHERE peo.joined_by = 'echo' LIMIT 1",
                [],
                |r| Ok((Id::from_bytes(r.get(0)?), r.get(1)?)),
            )?;
            Ok((line1.0, line1.1, echo.0, echo.1))
        })
        .unwrap();

    // First override line 1 to recording X (992), then pin its echo to C (990).
    at.library
        .history()
        .set_observation_recording(
            request(),
            crate::CorrectionTargets::Observations(vec![(line1_ep, line1_key)]),
            Some(rec_x),
            None,
            Some("override line 1 to X".to_owned()),
        )
        .unwrap();
    at.library
        .history()
        .set_observation_recording(
            request(),
            crate::CorrectionTargets::Observations(vec![(echo_ep, echo_key)]),
            Some(rec_c),
            Some(track_c),
            Some("pin echo to C".to_owned()),
        )
        .unwrap();
    assert_eq!(at.counted(), 2);

    // Merge recording X (992) into recording B via entity_successor at write.rev(),
    // and trigger catalog_changed(None): line 1 must regroup onto B before applying C.
    let scoped = request().scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
    at.library
        .write(scoped, move |write| {
            write.connection().execute(
                "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                 VALUES (992, 'recording', ?1, ?2)",
                (rec_b, write.rev()),
            )?;
            ritornel_history::catalog_changed(write, None)?;
            Ok(String::new())
        })
        .unwrap();
    assert_eq!(at.counted(), 1);
    assert_eq!(
        at.rows("SELECT recording_id FROM play_event WHERE counts"),
        ["990"]
    );
    at.stands();
}

#[test]
fn write_scope_for_log_reads() {
    let at = rig();
    let log = line(T0 - HOUR, 240_000, KITES);
    for touched in [crate::InvalidationSet::STATS, crate::InvalidationSet::NONE] {
        super::assert_non_catalog_commit(&at.library, touched, || {
            at.read(&log);
        });
    }
}

#[test]
fn write_scope_for_delivery_queue() {
    let at = rig();
    at.read(&line(T0 - HOUR, 240_000, KITES));
    super::assert_non_catalog_commit(&at.library, crate::InvalidationSet::NONE, || {
        assert_eq!(at.plan(), 1);
    });
}

#[test]
fn log_clock_invalidates_stats_only_when_plays_are_rederived() {
    use crate::sync::TargetChanges;
    use ritornel_contract::DeviceLogClock;

    let at = rig();
    let set_clock = |clock| {
        at.library
            .change_sync_target(
                request(),
                at.target,
                TargetChanges {
                    log_clock: Some(clock),
                    ..Default::default()
                },
            )
            .unwrap();
    };
    super::assert_non_catalog_commit(&at.library, InvalidationSet::NONE, || {
        set_clock(DeviceLogClock::Utc);
    });
    at.read(&line(T0 - HOUR, 240_000, KITES));
    super::assert_non_catalog_commit(&at.library, InvalidationSet::STATS, || {
        set_clock(DeviceLogClock::Local);
    });
}

#[test]
fn rockbox_log_folds_case_across_full_relative_path_and_preserves_ambiguity() {
    let at = rig();
    let stored = "Music/Борис/曲.mp3";
    at.write_file(1, 1, stored, T0 - DAY);
    let done = at.read(&line(T0 - HOUR, 240_000, "music/БОРИС/曲.mp3"));
    assert_eq!(done.matched, 1, "case-differing relative path must match");

    // Adding a second overlapping lifetime differing only by case makes a
    // folded log lookup ambiguous rather than picking one arbitrarily.
    let at2 = rig();
    at2.write_file(1, 1, "Music/Борис/曲.mp3", T0 - DAY);
    at2.write_file(1, 2, "Music/БОРИС/曲.mp3", T0 - DAY);
    let done2 = at2.read(&line(T0 - HOUR, 240_000, "music/борис/曲.mp3"));
    assert_eq!(
        done2.matched, 0,
        "multiple overlapping case-folded lifetimes must stay unmatched"
    );

    let obj = |path: &str, bytes: u64| ritornel_device::Object {
        key: ritornel_device::ObjectKey::Path(ritornel_device::ObjectPath::new(path).unwrap()),
        path: path.to_owned(),
        bytes,
        modified_ms: None,
    };
    let baseline = |object: i64, path: &str, bytes: u64| crate::sync::Baseline {
        object,
        appearance: 1,
        id: Id::from_bytes([1; 16]),
        album: None,
        object_key: ritornel_device::ObjectKey::Path(
            ritornel_device::ObjectPath::new(path).unwrap(),
        ),
        key: crate::transcode::ProjectionKey::from_bytes([7; 32]),
        signature: ritornel_device::Signature {
            bytes,
            sampled: ritornel_device::Digest([0; 32]),
        },
    };
    let ingest_with = |rig: &Rig, log_line: &str, ambiguous_paths: BTreeSet<String>| {
        let now = rig.clock.now();
        rig.library
            .history()
            .ingest_device_log(
                &DeviceLogRead {
                    target: rig.target,
                    log: "playback.log",
                    bytes: log_line.as_bytes(),
                    host: rig.server,
                    clock: Some(ClockPair {
                        device_ms: now + 2_000,
                        host_ms: now,
                    }),
                    host_zone: Some("Etc/UTC"),
                },
                &RockboxDriver::default(),
                &DeviceLogInventory {
                    ambiguous_paths,
                    ..Default::default()
                },
            )
            .unwrap()
    };

    // 1. Live directory listing with distinct folded-equivalent files (managed
    // `Music/Maße.mp3` and unmanaged `Music/Masse.mp3`) stays unmatched.
    let at3 = rig();
    at3.write_file(1, 1, "Music/Ma\u{00df}e.mp3", T0 - DAY);
    let seen = crate::sync::Seen {
        objects: vec![
            obj("Music/Ma\u{00df}e.mp3", 100),
            obj("Music/Masse.mp3", 200),
        ],
        ..Default::default()
    };
    let ambiguous_paths = seen.ambiguous_folded_paths(&[]);
    assert!(ambiguous_paths.contains(&ritornel_device::mounted::folded("Music/Masse.mp3")));
    let done3 = ingest_with(
        &at3,
        &line(T0 - HOUR, 240_000, "Music/Masse.mp3"),
        ambiguous_paths,
    );
    assert_eq!((done3.lines, done3.matched), (1, 0));
    assert!(at3.plays().is_empty());

    // 2. A case-only rename on a case-insensitive volume appears in `objects`
    // under its on-disk spelling and in `asked` under the recorded baseline
    // spelling from `stat`: that is one physical file and must still match.
    let at4 = rig();
    at4.write_file(1, 1, "Music/Борис/曲.mp3", T0 - DAY);
    let b4 = baseline(1, "Music/Борис/曲.mp3", 100);
    let mut asked4 = std::collections::BTreeMap::new();
    asked4.insert(b4.object_key.clone(), Some(obj("Music/Борис/曲.mp3", 100)));
    let seen4 = crate::sync::Seen {
        objects: vec![obj("Music/БОРИС/曲.mp3", 100)],
        asked: asked4,
        ..Default::default()
    };
    let ambiguous4 = seen4.ambiguous_folded_paths(&[b4]);
    assert!(
        ambiguous4.is_empty(),
        "stat alias for a case-renamed file must not flag ambiguity: {ambiguous4:?}"
    );
    let done4 = ingest_with(
        &at4,
        &line(T0 - HOUR, 240_000, "Music/БОРИС/曲.mp3"),
        ambiguous4,
    );
    assert_eq!((done4.lines, done4.matched), (1, 1));

    // 3. Distinct NFC and NFD files coexisting on a normalization-sensitive
    // volume (`Café.mp3` and `Cafe\u{301}.mp3`) must be flagged ambiguous.
    let at5 = rig();
    at5.write_file(1, 1, "Music/Caf\u{00e9}.mp3", T0 - DAY);
    let seen5 = crate::sync::Seen {
        objects: vec![
            obj("Music/Caf\u{00e9}.mp3", 100),
            obj("Music/Cafe\u{0301}.mp3", 200),
        ],
        ..Default::default()
    };
    let ambiguous5 = seen5.ambiguous_folded_paths(&[]);
    assert!(ambiguous5.contains(&ritornel_device::mounted::folded("Music/Cafe\u{0301}.mp3")));
    let done5 = ingest_with(
        &at5,
        &line(T0 - HOUR, 240_000, "Music/Cafe\u{0301}.mp3"),
        ambiguous5,
    );
    assert_eq!((done5.lines, done5.matched), (1, 0));

    // 4. Managed `Music/Maße.mp3` deleted (`asked` returns `None`) while an
    // unrelated live `Music/Masse.mp3` shares its folded key must stay
    // unmatched rather than crediting the deleted managed lifetime.
    let at6 = rig();
    at6.write_file(1, 1, "Music/Ma\u{00df}e.mp3", T0 - DAY);
    let b6 = baseline(1, "Music/Ma\u{00df}e.mp3", 100);
    let mut asked6 = std::collections::BTreeMap::new();
    asked6.insert(b6.object_key.clone(), None);
    let seen6 = crate::sync::Seen {
        objects: vec![obj("Music/Masse.mp3", 200)],
        asked: asked6,
        ..Default::default()
    };
    let ambiguous6 = seen6.ambiguous_folded_paths(&[b6]);
    assert!(ambiguous6.contains(&ritornel_device::mounted::folded("Music/Masse.mp3")));
    let done6 = ingest_with(
        &at6,
        &line(T0 - HOUR, 240_000, "Music/Masse.mp3"),
        ambiguous6,
    );
    assert_eq!((done6.lines, done6.matched), (1, 0));
}
