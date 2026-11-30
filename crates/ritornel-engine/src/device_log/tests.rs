//! Logs of an invented player, read by the family that reads a real one's:
//! what is archived, what each line resolves to, and what is sent.

use std::sync::Arc;

use ritornel_device_rockbox::RockboxDriver;
use rusqlite::types::ValueRef;

use super::*;
use crate::delivery_store::hold_sending;
use crate::playback::tests::{ALBUM, catalog};
use crate::testing::{CountingEntropy, FixedClock};
use crate::{Observations, ServerStore, Settled};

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
        self.library
            .write(request(), move |write| {
                write.connection().execute_batch(&sql)?;
                Ok(String::new())
            })
            .unwrap();
    }

    /// A player set up, on a volume, in its first epoch.
    fn player(&self, row: i64, id: Id, serial: &str) {
        let pid: String = id.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
        self.sql(format!(
            "INSERT INTO sync_target
               (id, public_id, kind, family, removable, name, setup, format_json, id3v1, layout,
                music_root, when_full, on_connect, read_plays, scrobble_plays, created_at_ms, rev)
             VALUES ({row}, X'{pid}', 'player', 'rockbox', 1, 'Invented player', 'ready', '{{}}', 0,
                     'artist_album', 'Music', 'ask', 'nothing', 1, 1, 1, 1);
             INSERT INTO sync_target_identity
               (target_id, transport, volume_serial, volume_bytes, first_seen_at_ms,
                last_seen_at_ms, rev)
             VALUES ({row}, 'mass_storage', '{serial}', 1000, 1, 1, 1);
             INSERT INTO sync_target_epoch (id, target_id, number, root_pid, started_at_ms, rev)
             VALUES ({row}, {row}, 1, randomblob(16), 1, 1);"
        ));
    }

    /// The player in `row` was sent the album's `file`, at `path`.
    fn write_file(&self, row: i64, file: i64, path: &str, at_ms: i64) {
        self.sql(format!(
            "INSERT INTO sync_object
               (target_id, epoch_id, appearance_id, source_item_id, source_revision_id,
                object_key, projection_key, size_bytes, sampled_hash, file_hash, written_at_ms,
                rev)
             SELECT {row}, {row}, a.appearance_id, a.source_item_id, si.current_revision_id,
                    '{path}', zeroblob(32), 9, zeroblob(32), zeroblob(32), {at_ms}, 1
             FROM assignment a JOIN source_item si ON si.id = a.source_item_id
             WHERE a.id = {file}"
        ));
    }

    fn end_file(&self, path: &str, at_ms: i64) {
        self.sql(format!(
            "UPDATE sync_object SET ended_at_ms = {at_ms}, end_reason = 'replaced'
             WHERE object_key = '{path}' AND ended_at_ms IS NULL"
        ));
    }

    fn forget(&self, row: i64) {
        self.sql(format!(
            "UPDATE sync_target SET setup = 'forgotten', forgotten_at_ms = 1 WHERE id = {row}"
        ));
    }

    fn read_by(&self, target: Id, log: &str, clock: Option<ClockPair>) -> DeviceLogIngested {
        self.library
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
        self.rows(
            "SELECT event_at_utc_ms, counts, clock_basis, outcome FROM play_event ORDER BY id",
        )
    }

    fn plan(&self) -> usize {
        self.library.plan_deliveries(self.account, 0).unwrap()
    }

    fn due(&self) -> Vec<crate::Due> {
        self.library
            .take_due_deliveries(self.account, 0, 50)
            .unwrap()
    }

    fn withdrawn(&self) -> Vec<String> {
        self.rows("SELECT detail FROM history_delivery WHERE state = 'withdrawn' ORDER BY id")
    }

    fn deliveries(&self) -> Vec<SyncDeviceDelivery> {
        let sending = SendingTo {
            account: self.account,
            from_ms: 0,
        };
        let (total, plays) = self
            .library
            .device_plays(self.target, Some(sending), 0, 100)
            .unwrap();
        assert_eq!(total, plays.len() as u64);
        let counts = self
            .library
            .device_play_counts(self.target, Some(sending))
            .unwrap();
        assert_eq!(counts.count, total);
        plays.into_iter().map(|play| play.delivery).collect()
    }

    /// A rebuild finds nothing to change.
    fn stands(&self) {
        let before = self.library.derived_history().unwrap();
        self.library
            .rebuild_history(request(), false, |_| String::new())
            .unwrap();
        assert_eq!(self.library.derived_history().unwrap(), before);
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
    let held = || at.rows("SELECT byte_offset, length(bytes) FROM device_log_segment ORDER BY id");
    assert_eq!(held(), [format!("0 {}", first.len())]);
    // The read is told by all of it, its cut line included.
    let told = |log: &str| {
        let hash = blake3::hash(log.as_bytes()).to_hex().to_uppercase();
        format!("{} {hash}", log.len())
    };
    let newest = || {
        at.rows("SELECT file_bytes, hex(file_hash) FROM device_log_read ORDER BY id DESC LIMIT 1")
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
        at.rows("SELECT generation, read_at_ms, host_zone FROM device_log_read ORDER BY id"),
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
            "SELECT json_extract(payload_json, '$.line'), local_date, local_hour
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
    let matched = "SELECT d.line_order, so.source_item_id, d.possible_repeat
         FROM observation_device_log d LEFT JOIN sync_object so ON so.id = d.sync_object_id
         ORDER BY d.observation_id";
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
        at.rows("SELECT not_before_ms, not_after_ms FROM play_event WHERE event_at_utc_ms IS NULL"),
        [format!("{} {T0}", T0 - DAY)]
    );
    let (_, plays) = at.library.device_plays(at.target, None, 0, 10).unwrap();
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
        at.rows("SELECT generation, byte_offset FROM device_log_segment ORDER BY id"),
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
        at.rows("SELECT max(generation) FROM device_log_segment"),
        ["3"]
    );
    // A possible repeat is neither counted nor sent.
    assert_eq!(at.plan(), 2);
    assert!(at.deliveries().contains(&SyncDeviceDelivery::NotSent {
        why: SyncDeviceNotSent::Undated
    }));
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
            at.rows("SELECT generation, file_bytes FROM device_log_read ORDER BY id"),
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
            at.rows("SELECT generation, byte_offset FROM device_log_segment ORDER BY id"),
            ["1 0", "2 0"]
        );
        assert_eq!(at.plays().len(), 3);
        at.stands();
    }
    // One that never held a line has none to lose.
    let at = rig();
    assert_eq!(at.read(""), DeviceLogIngested::default());
    assert_eq!(at.rows("SELECT count(*) FROM device_log_read"), ["0"]);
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
        "DROP TRIGGER sync_object_ends_once;
         UPDATE sync_object SET object_key = '{LANTERN}' WHERE object_key = '{}'",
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
            "SELECT so.source_item_id FROM observation_device_log d
             LEFT JOIN sync_object so ON so.id = d.sync_object_id ORDER BY d.observation_id"
        ),
        ["1", "4", "-", "2"]
    );
    assert_eq!(at.plays().len(), 3);
    at.stands();
}

#[test]
fn a_preview_takes_one_play_for_each_there_is_and_one_for_each_scrobble() {
    let other = Id::from_bytes([0xd2; 16]);
    let one = line(T0 - HOUR, 240_000, KITES);
    let alike = |n: usize| one.repeat(n);
    // The log has an endpoint of its own, as once it was read.
    let opening = line(946_685_416_000, 1, "Music/theirs.mp3");
    let preview = |at: &Rig, n: usize| {
        let log = format!("{opening}{}", alike(n));
        let read = DeviceLogRead {
            target: at.target,
            log: "playback.log",
            bytes: log.as_bytes(),
            host: at.server,
            clock: Some(ClockPair {
                device_ms: T0,
                host_ms: T0,
            }),
            host_zone: Some("Etc/UTC"),
        };
        let sending = SendingTo {
            account: at.account,
            from_ms: 0,
        };
        at.library
            .preview_device_log(&read, &RockboxDriver::default(), Some(sending))
            .unwrap()
            .to_scrobble
    };
    let rig = || {
        let at = rig();
        at.read(&opening);
        at
    };
    let at = rig();
    assert_eq!([preview(&at, 1), preview(&at, 2)], [1, 2]);
    // Another log's play takes the first.
    at.player(2, other, "another");
    at.write_file(2, 1, KITES, T0 - DAY);
    at.read_by(other, &alike(1), None);
    assert_eq!([preview(&at, 1), preview(&at, 2)], [0, 1]);
    at.read_by(other, &alike(2), None);
    assert_eq!([preview(&at, 2), preview(&at, 3)], [0, 1]);
    // And so it comes out.
    at.read(&format!("{opening}{}", alike(3)));
    assert_eq!(at.plays().len(), 3);
    // A scrobble from elsewhere stands for one, and two for two.
    let at = rig();
    at.scrobbled(T0 - HOUR - 240_000, "Paper Kites");
    assert_eq!([preview(&at, 1), preview(&at, 2)], [0, 1]);
    at.scrobbled(T0 - HOUR - 240_000 + 1000, "Paper Kites");
    assert_eq!([preview(&at, 2), preview(&at, 3)], [0, 1]);
    at.read(&format!("{opening}{}", alike(3)));
    assert_eq!(at.plan(), 1);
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
    let listener = at.library.default_listener().unwrap().unwrap();
    at.library
        .set_zone_periods(
            request(),
            listener,
            None,
            vec![crate::ZonePeriodRow {
                zone: "Asia/Tokyo".to_owned(),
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
    let read = DeviceLogRead {
        target: at.target,
        log: "playback.log",
        bytes: log.as_bytes(),
        host: at.server,
        clock,
        host_zone: Some("Etc/UTC"),
    };
    let sending = SendingTo {
        account: at.account,
        from_ms: 0,
    };
    let preview = at
        .library
        .preview_device_log(&read, &RockboxDriver::default(), Some(sending))
        .unwrap();
    assert_eq!(preview.to_scrobble, 1);
    // And so it comes out: the first joins the one play there is (`other`'s
    // play plus the one new play from `at.target` are planned; `other`'s
    // `possible_repeat` is not).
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
    let matched = "SELECT so.source_item_id FROM observation_device_log d
         LEFT JOIN sync_object so ON so.id = d.sync_object_id ORDER BY d.observation_id";
    assert_eq!(at.rows(matched), ["4", "4"]);
    // With nothing after it, it is of no file.
    let at = rig();
    at.end_file(KITES, T0 - DAY);
    at.read(&line(reset, 240_000, KITES));
    assert_eq!(at.rows(matched), ["-"]);
    // One that ended so after its line was read keeps its bounds in order.
    let at = rig();
    at.read(&line(reset, 240_000, KITES));
    at.end_file(KITES, T0 - DAY);
    at.library
        .rebuild_history(request(), false, |_| String::new())
        .unwrap();
    assert_eq!(
        at.rows("SELECT not_before_ms, not_after_ms FROM play_event"),
        [format!("{0} {0}", T0 - DAY)]
    );
}

#[test]
fn a_log_is_only_previewed_until_its_player_is_set_up_and_its_plays_are_read() {
    let agreed = Some(ClockPair {
        device_ms: T0,
        host_ms: T0,
    });
    let written = "SELECT (SELECT count(*) FROM device_log_read)
         + (SELECT count(*) FROM history_endpoint WHERE kind = 'device_log')
         + (SELECT count(*) FROM history_observation)
         + (SELECT count(*) FROM sync_target WHERE last_read_at_ms IS NOT NULL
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
        at.sql(format!("UPDATE sync_target SET {unread}"));
        let read = DeviceLogRead {
            target: at.target,
            log: "playback.log",
            bytes: log.as_bytes(),
            host: at.server,
            clock: agreed,
            host_zone: Some("Etc/UTC"),
        };
        assert!(at.library.ingest_device_log(&read, &driver).is_err());
        assert_eq!(at.rows(written), ["0"], "{unread}");
        let preview = at.library.preview_device_log(&read, &driver, None).unwrap();
        assert_eq!((preview.read, preview.matched), (3, 0));
        assert_eq!(at.rows(written), ["0"], "{unread}");
    }
    // One that would take a forgotten player's endpoint sees what it would
    // come to, and takes nothing.
    let at = rig();
    let opening = line(T0 - HOUR, 240_000, KITES);
    at.read(&opening);
    at.forget(1);
    let new = Id::from_bytes([0xd2; 16]);
    at.player(2, new, "serial");
    at.sql("UPDATE sync_target SET setup = 'new' WHERE id = 2".to_owned());
    let longer = format!(
        "{opening}{}{}{}",
        line(T0 - HOUR / 2, 240_000, LANTERN),
        line(T0 - HOUR / 3, 20_000, LANTERN),
        line(T0 - HOUR, 240_000, "Music/theirs.mp3")
    );
    let read = DeviceLogRead {
        target: new,
        log: "playback.log",
        bytes: longer.as_bytes(),
        host: at.server,
        clock: agreed,
        host_zone: Some("Etc/UTC"),
    };
    let sending = SendingTo {
        account: at.account,
        from_ms: 0,
    };
    let before = at.rows(written);
    let preview = |read: &DeviceLogRead<'_>, sending| {
        at.library
            .preview_device_log(read, &driver, sending)
            .unwrap()
    };
    let found = preview(&read, Some(sending));
    assert_eq!((found.read, found.matched, found.to_scrobble), (3, 2, 1));
    assert_eq!(preview(&read, None).to_scrobble, 0);
    // One of another listener's, one that is bound to nothing, and one the
    // account has from elsewhere.
    at.sql(
        "INSERT INTO listener (id, public_id, name, rev) VALUES (50, randomblob(16), 'Other', 1);
         UPDATE sync_target SET listener_id = 50 WHERE id = 2"
            .to_owned(),
    );
    assert_eq!(preview(&read, Some(sending)).to_scrobble, 0);
    at.sql("UPDATE sync_target SET listener_id = NULL WHERE id = 2".to_owned());
    assert_eq!(preview(&read, Some(sending)).to_scrobble, 1);
    let late = SendingTo {
        from_ms: T0,
        ..sending
    };
    assert_eq!(preview(&read, Some(late)).to_scrobble, 0);
    let unchecked = DeviceLogRead {
        clock: None,
        ..read
    };
    assert_eq!(preview(&unchecked, Some(sending)).to_scrobble, 1);
    let wrong_clock = DeviceLogRead {
        clock: Some(ClockPair {
            device_ms: T0 + 2 * MINUTE,
            host_ms: T0,
        }),
        ..read
    };
    assert_eq!(preview(&wrong_clock, Some(sending)).to_scrobble, 0);
    assert_eq!(at.rows(written), before);
    at.scrobbled(T0 - HOUR / 2 - 240_000, "Lanternfish");
    assert_eq!(preview(&read, Some(sending)).to_scrobble, 0);
    let sooner = longer.replace(
        &line(T0 - HOUR / 2, 240_000, LANTERN),
        &line(T0 - HOUR / 4, 240_000, LANTERN),
    );
    let sooner = DeviceLogRead {
        bytes: sooner.as_bytes(),
        ..read
    };
    assert_eq!(preview(&sooner, Some(sending)).to_scrobble, 1);
    // A play that another log's line made already is the one it would join.
    let third = Id::from_bytes([0xd3; 16]);
    at.player(3, third, "elsewhere");
    at.write_file(3, 2, LANTERN, T0 - DAY);
    at.read_by(third, &line(T0 - HOUR / 4, 240_000, LANTERN), None);
    assert_eq!(preview(&sooner, Some(sending)).to_scrobble, 0);
    let sooner = longer.replace(
        &line(T0 - HOUR / 2, 240_000, LANTERN),
        &line(T0 - HOUR / 5, 240_000, LANTERN),
    );
    let sooner = DeviceLogRead {
        bytes: sooner.as_bytes(),
        ..read
    };
    assert_eq!(preview(&sooner, Some(sending)).to_scrobble, 1);
    at.sql(
        "DROP TRIGGER assignment_no_delete; DELETE FROM assignment WHERE source_item_id = 2"
            .to_owned(),
    );
    let unbound = preview(&sooner, Some(sending));
    assert_eq!((unbound.matched, unbound.to_scrobble), (2, 0));
}

#[test]
fn a_player_set_up_again_takes_its_old_endpoint_only_on_evidence_that_points_one_way() {
    let log = format!(
        "{}{}",
        line(T0 - HOUR, 240_000, KITES),
        line(T0 - 30 * MINUTE, 240_000, LANTERN)
    );
    let (opening, again) = (&log[..line(T0 - HOUR, 240_000, KITES).len()], &log);
    let new = Id::from_bytes([0xd2; 16]);
    let endpoints = "SELECT count(*) FROM history_endpoint WHERE kind = 'device_log'";
    // The volume it was known by, and a log that opens with what is held.
    let at = rig();
    at.read(opening);
    at.forget(1);
    at.player(2, new, "serial");
    let done = at.read_by(new, again, None);
    assert!(done.rebound);
    assert_eq!(
        (done.lines, done.matched),
        (1, 1),
        "its old files are known"
    );
    assert_eq!(at.rows(endpoints), ["1"]);
    assert_eq!(at.plays().len(), 2);
    at.stands();
    // Another volume, another log, a player still in use, or an archive that
    // holds nothing.
    for why in ["volume", "log", "in use", "empty", "two"] {
        let at = rig();
        match why {
            "empty" => drop(at.read("")),
            _ => drop(at.read(opening)),
        }
        let mut serial = "serial";
        match why {
            "volume" => serial = "another",
            "two" => {
                // Two forgotten players of that volume with the same log.
                at.forget(1);
                at.player(3, Id::from_bytes([0xd3; 16]), "elsewhere");
                at.read_by(Id::from_bytes([0xd3; 16]), opening, None);
                at.forget(3);
                at.sql("UPDATE sync_target_identity SET volume_serial = 'serial'".to_owned());
            }
            _ => {}
        }
        if why != "in use" {
            at.forget(1);
        }
        at.player(2, new, serial);
        let read = match why {
            "log" => format!("# another\n{log}"),
            _ => log.clone(),
        };
        let done = at.read_by(new, &read, None);
        assert!(!done.rebound, "{why}");
        // The lines are of no file this player was sent, and say so.
        assert_eq!((done.lines, done.matched), (2, 0), "{why}");
    }
}

#[test]
fn a_matched_dated_play_whose_clock_was_checked_is_sent_once_and_its_echo_joins_it() {
    let at = rig();
    assert_eq!(at.library.device_connect_by(at.target).unwrap(), None);
    at.read(&line(T0 - HOUR, 240_000, KITES));
    assert_eq!(
        at.library.device_connect_by(at.target).unwrap(),
        Some(T0 + SEND_WITHIN_MS)
    );
    assert_eq!(at.deliveries(), [SyncDeviceDelivery::Pending]);
    assert_eq!((at.plan(), at.plan()), (1, 0));
    let [due] = at.due().try_into().unwrap();
    assert_eq!(
        (due.title.as_str(), due.timestamp_s),
        ("Paper Kites", (T0 - HOUR - 240_000) / 1000)
    );
    at.library
        .settle_deliveries(vec![(
            due.delivery,
            Settled::Accepted {
                artist: due.artist,
                title: due.title,
            },
        )])
        .unwrap();
    assert_eq!(at.deliveries(), [SyncDeviceDelivery::Accepted]);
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
    let not = |why| [SyncDeviceDelivery::NotSent { why }];
    let agreed = |now| {
        Some(ClockPair {
            device_ms: now,
            host_ms: now,
        })
    };
    // No clock was seen at the read: opt-in scrobbling passes.
    let at = rig();
    at.read_by(at.target, &line(T0 - HOUR, 240_000, KITES), None);
    assert_eq!(at.deliveries(), [SyncDeviceDelivery::Pending]);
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
    assert_eq!(at.deliveries(), not(SyncDeviceNotSent::ClockWrong));
    for (path, at_ms, why) in [
        ("Music/theirs.mp3", T0 - HOUR, SyncDeviceNotSent::Unmatched),
        (KITES, T0 - 2 * DAY, SyncDeviceNotSent::Undated),
        (KITES, T0 + MINUTE, SyncDeviceNotSent::Undated),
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
        at.sql(format!("UPDATE sync_target SET {off}"));
        assert_eq!(at.plan(), 0, "{off}");
        assert_eq!(at.deliveries(), not(SyncDeviceNotSent::ScrobblingOff));
        assert_eq!(at.library.device_connect_by(at.target).unwrap(), None);
    }
    // The account's is off, or came on after the play.
    let at = rig();
    at.read(&line(T0 - HOUR, 240_000, KITES));
    assert_eq!(at.library.plan_deliveries(at.account, T0).unwrap(), 0);
    let late = SendingTo {
        account: at.account,
        from_ms: T0,
    };
    for sending in [None, Some(late)] {
        let (_, plays) = at.library.device_plays(at.target, sending, 0, 9).unwrap();
        assert_eq!([plays[0].delivery], not(SyncDeviceNotSent::ScrobblingOff));
    }
    // Thirteen days, to the millisecond (checked on the derived start instant).
    let at = rig();
    at.sql("DROP TRIGGER sync_object_ends_once; UPDATE sync_object SET written_at_ms = 1".into());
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
        not(SyncDeviceNotSent::TooOld)[0],
        "the older one"
    );
}

#[test]
fn the_settings_and_the_window_are_asked_again_when_a_play_is_sent() {
    for (change, why) in [
        (
            "UPDATE sync_target SET scrobble_plays = 0",
            "its player's scrobbling is off, or its clock was wrong",
        ),
        (
            "UPDATE sync_target SET setup = 'forgotten', forgotten_at_ms = 1",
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
        assert_eq!(at.deliveries(), [SyncDeviceDelivery::Withdrawn]);
    }
    // And the account's, from when it was last turned on.
    let at = rig();
    at.read(&line(T0 - HOUR, 240_000, KITES));
    at.plan();
    assert!(
        at.library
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
    assert_eq!(at.withdrawn(), [crate::delivery_store::ALREADY_SCROBBLED]);
}

#[test]
fn after_a_restore_a_players_plays_wait_for_the_import_and_none_is_sent_twice() {
    let restore = |at: &Rig| {
        at.library
            .write(request(), move |write| {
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
    assert!(at.library.release_hold(at.account).unwrap());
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
    assert!(at.library.release_hold(at.account).unwrap());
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
        at.library.delivery_counts(at.account).unwrap(),
        [("accepted".to_owned(), 1)]
    );
    assert_eq!((at.plan(), at.plays().len()), (0, 2));
    at.stands();
    // With no clock reported at all, the already-scrobbled play reconciles
    // and the unsent play is planned once.
    let at = rig();
    restore(&at);
    at.scrobbled(T0 - HOUR - 240_000, "Paper Kites");
    assert!(at.library.release_hold(at.account).unwrap());
    at.clock.set(T0 + HOUR);
    at.read_by(at.target, &log, None);
    assert_eq!(
        at.library.delivery_counts(at.account).unwrap(),
        [("accepted".to_owned(), 1)]
    );
    assert_eq!((at.plan(), at.plays().len()), (1, 2));
    at.stands();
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
            "DROP TRIGGER sync_object_ends_once; UPDATE sync_object SET written_at_ms = 1".into(),
        );
        let ended = T0 - 6 * HOUR;
        let played = ended - 240_000;
        // Unchecked read (as Rockbox produces) so changing the zone period
        // shifts the play without contradicting a live clock reading.
        at.read_by(at.target, &line(ended, 240_000, KITES), None);
        assert_eq!(at.plan(), 1);
        let [due] = at.due().try_into().unwrap();
        at.library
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
        let listener = at.library.default_listener().unwrap().unwrap();
        at.library
            .set_zone_periods(
                request(),
                listener,
                None,
                vec![crate::ZonePeriodRow {
                    zone: "America/New_York".to_owned(),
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
        at.library
            .write(request(), |write| {
                let line: i64 = write.connection().query_row(
                    "SELECT id FROM history_observation WHERE kind = 'device_log'",
                    [],
                    |row| row.get(0),
                )?;
                crate::history_store::exclude(write, &[line], "not mine", None, PlayRule::CURRENT)?;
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
        assert_eq!(at.deliveries(), [SyncDeviceDelivery::Pending]);
        exclude(&at);
        assert_eq!(at.deliveries(), [SyncDeviceDelivery::Withdrawn]);
        assert_eq!((at.plan(), at.due().len()), (0, 0));
    }
    let at = rig();
    at.read(&line(T0 - HOUR, 240_000, KITES));
    let art = Id::from_bytes([0xc0; 16]);
    at.sql(format!(
        "INSERT INTO picture (id, public_id, content_hash, mime_type, size_bytes, rev)
         VALUES (1, X'{}', randomblob(32), 'image/jpeg', 9, 1);
         INSERT INTO release (id, public_id, release_group_id, canonical_id, display_picture_id, rev)
         SELECT 90, randomblob(16), release_group_id, 90, 1, 1 FROM release LIMIT 1;
         UPDATE release SET redirect_to_id = 90, canonical_id = 90 WHERE id <> 90;",
        art.as_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    ));
    let (_, plays) = at.library.device_plays(at.target, None, 0, 9).unwrap();
    assert_eq!(plays[0].art_id, Some(art));
    // A device there is not is told from one with no plays.
    let nobody = Id::from_bytes([9; 16]);
    assert!(matches!(
        at.library.device_plays(nobody, None, 0, 9),
        Err(Error::NotFound(_))
    ));
    assert!(at.library.device_play_counts(nobody, None).is_err());
}

#[test]
fn an_unbound_play_is_exported_by_the_file_its_line_was_of() {
    let at = rig();
    at.read(&line(T0 - HOUR, 240_000, KITES));
    at.sql(
        "DROP TRIGGER assignment_no_delete; DELETE FROM assignment WHERE source_item_id = 1"
            .to_owned(),
    );
    at.library
        .rebuild_history(request(), false, |_| String::new())
        .unwrap();
    assert_eq!(
        at.rows("SELECT count(*) FROM play_event WHERE recording_id IS NULL"),
        ["1"]
    );
    let into = crate::testing::Scratch::new();
    at.library.export_record(into.path(), T0).unwrap();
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
        let listener = at.library.default_listener().unwrap().unwrap();
        // The player's clock is New York's, five hours behind: what it wrote
        // an hour ago by UTC would be later than the read.
        at.library
            .set_zone_periods(
                request(),
                listener,
                None,
                vec![crate::ZonePeriodRow {
                    zone: "America/New_York".to_owned(),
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
                    "SELECT e.public_id, o.source_key FROM history_observation o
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
            .set_observation_recording(request(), targets, None, None, None)
            .unwrap();
        // What a rebuild and a scan find is the same.
        at.stands();
        at.library
            .write(request(), |write| {
                crate::history_store::rebind(write)?;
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
    at.library.export_record(into.path(), T0).unwrap();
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
    assert_eq!(log["endedAtWall"], "2026-11-15T20:00:00");
    assert_eq!(log["logClock"], "local");
    assert_eq!(log["readAt"], "2026-11-15T21:00:00Z");
    assert_eq!(log["clock"]["agreed"], true);
    assert_eq!(log["clock"]["hostZone"], "Etc/UTC");
    assert_eq!(log["file"]["path"], KITES);
    assert_eq!(log["file"]["writtenAt"], "2026-11-14T21:00:00Z");
    assert_eq!(matched["record"]["hostZone"], "Etc/UTC");
    assert_eq!(theirs["deviceLog"]["file"], serde_json::Value::Null);
    assert_eq!(theirs["deviceLog"]["path"], "Music/theirs.mp3");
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
    assert!(at.library.ingest_device_log(&read, &driver).is_err());
    let unknown = DeviceLogRead {
        target: Id::from_bytes([9; 16]),
        ..read
    };
    assert!(at.library.ingest_device_log(&unknown, &driver).is_err());
}

#[test]
fn a_utc_target_dates_directly_and_changing_log_clock_reevaluates_dates_and_clock_agreement() {
    // Player in America/New_York (UTC-5 in November). Its clock actually shows
    // New York local wall time (T0 - 5h), but log_clock starts as 'utc'.
    let at = rig();
    at.sql("UPDATE sync_target SET log_clock = 'utc' WHERE id = 1".into());
    let local_end = T0 - 6 * HOUR;
    at.library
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
        [SyncDeviceDelivery::NotSent {
            why: SyncDeviceNotSent::ClockWrong
        }]
    );
    at.stands();

    // Flipping log_clock to 'local' and rebuilding re-dates the play +5h and
    // makes the stored clock reading agree, unlocking delivery.
    at.sql("UPDATE sync_target SET log_clock = 'local' WHERE id = 1".into());
    at.library
        .rebuild_history(request(), false, |_| String::new())
        .unwrap();
    assert_eq!(
        at.plays(),
        [format!(
            "{} 1 device_wall listened",
            local_end + 5 * HOUR - 240_000
        )]
    );
    assert_eq!(at.deliveries(), [SyncDeviceDelivery::Pending]);
    assert_eq!(at.plan(), 1);
    let [due] = at.due().try_into().unwrap();
    assert_eq!(due.timestamp_s, (local_end + 5 * HOUR - 240_000) / 1000);
    at.stands();
}

#[test]
fn readopting_a_forgotten_endpoint_rederives_plays_and_export_keeps_forgotten_utc() {
    // Target 1 ('local') ingests a matched and an unmatched line in
    // America/New_York and is forgotten.
    let at = rig();
    let local_end = T0 - 6 * HOUR;
    let log = format!(
        "{}{}",
        line(local_end, 240_000, KITES),
        line(local_end, 240_000, "Music/unmatched.mp3")
    );
    at.library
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
        )
        .unwrap();
    assert_eq!(
        at.plays(),
        [format!(
            "{} 1 device_wall listened",
            local_end + 5 * HOUR - 240_000
        )]
    );
    at.forget(1);

    // Target 2 shares the volume ("serial"), has log_clock explicitly set to
    // 'utc', and re-adopts the forgotten endpoint with the identical log.
    let second = Id::from_bytes([0xd8; 16]);
    at.player(2, second, "serial");
    at.sql("UPDATE sync_target SET log_clock = 'utc' WHERE id = 2".into());
    let done = at
        .library
        .ingest_device_log(
            &DeviceLogRead {
                target: second,
                log: "playback.log",
                bytes: log.as_bytes(),
                host: at.server,
                clock: None,
                host_zone: Some("America/New_York"),
            },
            &RockboxDriver::default(),
        )
        .unwrap();
    assert!(done.rebound);
    assert_eq!(done.lines, 0);
    // Existing play must be rederived immediately under 'utc' (5h earlier).
    assert_eq!(
        at.plays(),
        [format!("{} 1 device_wall listened", local_end - 240_000)]
    );
    at.stands();

    // Forgetting Target 2 keeps 'utc' (most recently forgotten) for both the
    // matched line (whose sync_object belonged to Target 1) and the unmatched
    // line in export and rebuild.
    at.sql("UPDATE sync_target SET setup = 'forgotten', forgotten_at_ms = 2 WHERE id = 2".into());
    at.stands();
    let into = crate::testing::Scratch::new();
    at.library.export_record(into.path(), T0 + 10_000).unwrap();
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

    // Target 3 with log_clock = NULL inherits 'utc' on re-adoption.
    let third = Id::from_bytes([0xd9; 16]);
    at.player(3, third, "serial");
    let done = at
        .library
        .ingest_device_log(
            &DeviceLogRead {
                target: third,
                log: "playback.log",
                bytes: log.as_bytes(),
                host: at.server,
                clock: None,
                host_zone: Some("America/New_York"),
            },
            &RockboxDriver::default(),
        )
        .unwrap();
    assert!(done.rebound);
    assert_eq!(
        at.rows("SELECT log_clock FROM sync_target WHERE id = 3"),
        ["utc"]
    );
    at.stands();
}

#[test]
fn restore_reconciles_device_plays_across_a_log_clock_flip_without_double_scrobbling() {
    let restore = |at: &Rig| {
        at.library
            .write(request(), move |write| {
                hold_sending(write.connection(), T0)?;
                Ok(String::new())
            })
            .unwrap();
    };
    let local_end = T0 - 6 * HOUR;
    let utc_start = local_end - 240_000;
    let log = line(local_end, 240_000, KITES);

    // (a) Unplanned and pre-planned pending deliveries at hold release: backup
    // had 'local' (NYC, +5h), post-backup flipped to 'utc' and scrobbled at
    // utc_start.
    for pre_planned in [false, true] {
        let at = rig();
        at.library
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
            )
            .unwrap();
        if pre_planned {
            assert_eq!(at.plan(), 1);
        }
        restore(&at);
        at.scrobbled(utc_start, "Paper Kites");
        assert!(at.library.release_hold(at.account).unwrap());
        assert_eq!(
            at.library.delivery_counts(at.account).unwrap(),
            [("accepted".to_owned(), 1)],
            "pre_planned={pre_planned}"
        );
        assert_eq!(at.plan(), 0, "pre_planned={pre_planned}");
        assert!(at.due().is_empty(), "pre_planned={pre_planned}");
        assert_eq!(at.plays().len(), 1, "pre_planned={pre_planned}");
        at.stands();
    }

    // (b) Late ingest after hold release: backup taken before log read under
    // 'local' (NYC); post-backup switched to 'utc' and scrobbled at utc_start;
    // restored library imports utc_start, releases hold, then reads the log.
    let at = rig();
    restore(&at);
    at.scrobbled(utc_start, "Paper Kites");
    assert!(at.library.release_hold(at.account).unwrap());
    at.clock.set(T0 + HOUR);
    at.library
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
        )
        .unwrap();
    assert_eq!(
        at.library.delivery_counts(at.account).unwrap(),
        [("accepted".to_owned(), 1)]
    );
    assert_eq!(at.plan(), 0);
    assert!(at.due().is_empty());
    assert_eq!(at.plays().len(), 1);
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
    let (_, plays) = at.library.device_plays(other, sending, 0, 10).unwrap();
    assert_eq!(plays.len(), 1);
    assert_eq!(
        plays[0].delivery,
        SyncDeviceDelivery::NotSent {
            why: SyncDeviceNotSent::ClockWrong
        }
    );
    at.stands();
}

#[test]
fn shifted_restore_matching_never_steals_exact_echoes_or_moves_attempted_deliveries() {
    let restore = |at: &Rig| {
        at.library
            .write(request(), move |write| {
                hold_sending(write.connection(), T0)?;
                Ok(String::new())
            })
            .unwrap();
    };
    let ends = [
        T0 - 4 * HOUR,
        T0 - 4 * HOUR + 15 * MINUTE,
        T0 - 4 * HOUR + 30 * MINUTE,
        T0 - 4 * HOUR + 45 * MINUTE,
    ];
    let log: String = ends.iter().map(|&end| line(end, 240_000, KITES)).collect();

    // Probe 1 (`release_hold`): 4 plays 15 min apart, imports at plays 1..=3,
    // play 0 unsent -> plays 1..=3 match exact seconds; ONLY play 0 is sent.
    let at = rig();
    at.read_by(at.target, &log, None);
    restore(&at);
    for &end in &ends[1..] {
        at.scrobbled(end - 240_000, "Paper Kites");
    }
    assert!(at.library.release_hold(at.account).unwrap());
    assert_eq!(
        at.library.delivery_counts(at.account).unwrap(),
        [("accepted".to_owned(), 3)]
    );
    assert_eq!(at.plan(), 1);
    let [due] = at.due().try_into().unwrap();
    assert_eq!(due.timestamp_s, (ends[0] - 240_000) / 1000);
    at.stands();

    // Probe 2 (late ingest batch): same 4 plays read after hold release ->
    // plays 1..=3 match exact seconds; ONLY play 0 is sent.
    let at = rig();
    restore(&at);
    for &end in &ends[1..] {
        at.scrobbled(end - 240_000, "Paper Kites");
    }
    assert!(at.library.release_hold(at.account).unwrap());
    at.clock.set(T0 + HOUR);
    at.read_by(at.target, &log, None);
    assert_eq!(
        at.library.delivery_counts(at.account).unwrap(),
        [("accepted".to_owned(), 3)]
    );
    assert_eq!(at.plan(), 1);
    let [due] = at.due().try_into().unwrap();
    assert_eq!(due.timestamp_s, (ends[0] - 240_000) / 1000);
    at.stands();

    // Probe 3 (two players, one scrobble_plays = 0 at 12:00, one scrobbling at
    // 12:15, import at 12:15): scrobbling player's exact play takes the import
    // and nothing is re-sent.
    let at = rig();
    let other = Id::from_bytes([0xdb; 16]);
    at.player(2, other, "other-serial");
    at.write_file(2, 1, KITES, T0 - DAY);
    at.sql("UPDATE sync_target SET scrobble_plays = 0 WHERE id = 1".into());
    at.read_by(at.target, &line(ends[0], 240_000, KITES), None);
    at.read_by(other, &line(ends[1], 240_000, KITES), None);
    restore(&at);
    at.scrobbled(ends[1] - 240_000, "Paper Kites");
    assert!(at.library.release_hold(at.account).unwrap());
    assert_eq!(
        at.library.delivery_counts(at.account).unwrap(),
        [("accepted".to_owned(), 1)]
    );
    assert_eq!(at.plan(), 0);
    assert!(at.due().is_empty());
    at.stands();

    // Probe 4 (attempted pending delivery): attempts > 0 stays pinned to its
    // queued second and never accepts a 15-minute-shifted import.
    let at = rig();
    at.read_by(at.target, &line(ends[0], 240_000, KITES), None);
    assert_eq!(at.plan(), 1);
    let [due] = at.due().try_into().unwrap();
    at.library
        .settle_deliveries(vec![(
            due.delivery,
            Settled::Later {
                detail: "retry".to_owned(),
                at_ms: T0,
            },
        )])
        .unwrap();
    restore(&at);
    at.scrobbled(ends[1] - 240_000, "Paper Kites");
    assert!(at.library.release_hold(at.account).unwrap());
    assert_eq!(
        at.library.delivery_counts(at.account).unwrap(),
        [("pending".to_owned(), 1)]
    );
    let [still] = at.due().try_into().unwrap();
    assert_eq!(still.timestamp_s, (ends[0] - 240_000) / 1000);
    at.stands();

    // Probe 5 (fresh post-restore file): hold releases at T0, file is synced
    // at T0 + 5m, played at T0 + 15m -> must NOT match an import at T0 - 45m
    // whose implied end predates `written_at_ms`.
    let at = rig();
    at.scrobbled(T0 - 45 * MINUTE, "Paper Kites");
    restore(&at);
    assert!(at.library.release_hold(at.account).unwrap());
    at.sql(format!(
        "DROP TRIGGER sync_object_ends_once;
         UPDATE sync_object SET written_at_ms = {} WHERE object_key = '{KITES}'",
        T0 + 5 * MINUTE
    ));
    at.clock.set(T0 + 25 * MINUTE);
    at.read_by(at.target, &line(T0 + 19 * MINUTE, 240_000, KITES), None);
    assert!(at.library.delivery_counts(at.account).unwrap().is_empty());
    assert_eq!(at.plan(), 1);
    at.stands();

    // Probe 6 (unrelated play at same second): Track A at S has its own
    // accepted echo; late Track B with opposite-clock import at S still
    // reconciles instead of being blocked by Track A.
    let at = rig();
    let local_end = T0 - 6 * HOUR;
    let utc_start = local_end - 240_000;
    at.read_by(
        at.target,
        &line(utc_start + 240_000, 240_000, LANTERN),
        None,
    );
    assert_eq!(at.plan(), 1);
    let [due_lantern] = at.due().try_into().unwrap();
    at.library
        .settle_deliveries(vec![(
            due_lantern.delivery,
            Settled::Accepted {
                artist: "Invented Artist".to_owned(),
                title: "Lanternfish".to_owned(),
            },
        )])
        .unwrap();
    restore(&at);
    at.scrobbled(utc_start, "Lanternfish");
    at.scrobbled(utc_start, "Paper Kites");
    assert!(at.library.release_hold(at.account).unwrap());
    at.clock.set(T0 + HOUR);
    at.library
        .ingest_device_log(
            &DeviceLogRead {
                target: at.target,
                log: "playback.log",
                bytes: line(local_end, 240_000, KITES).as_bytes(),
                host: at.server,
                clock: None,
                host_zone: Some("America/New_York"),
            },
            &RockboxDriver::default(),
        )
        .unwrap();
    assert_eq!(
        at.library.delivery_counts(at.account).unwrap(),
        [("accepted".to_owned(), 2)]
    );
    assert_eq!(at.plan(), 0);
    at.stands();

    // Probe 7 (exact corrected-name echo beats shifted match): Play at ends[0]
    // is "Paper Kites", play at ends[1] is "Paper Kites (Remastered)", import
    // at ends[1] is "Paper Kites" -> ends[1] claims the corrected exact echo
    // and ends[0] is sent.
    let at = rig();
    at.sql(
        "UPDATE track_appearance SET display_title = 'Paper Kites (Remastered)' WHERE id = 2"
            .into(),
    );
    at.sql("UPDATE recording SET display_title = 'Paper Kites (Remastered)' WHERE id = 2".into());
    let mixed = format!(
        "{}{}",
        line(ends[0], 240_000, KITES),
        line(ends[1], 240_000, LANTERN)
    );
    at.read_by(at.target, &mixed, None);
    restore(&at);
    at.scrobbled(ends[1] - 240_000, "Paper Kites");
    assert!(at.library.release_hold(at.account).unwrap());
    assert_eq!(
        at.library.delivery_counts(at.account).unwrap(),
        [("accepted".to_owned(), 1)]
    );
    assert_eq!(at.plan(), 1);
    let [due] = at.due().try_into().unwrap();
    assert_eq!(due.timestamp_s, (ends[0] - 240_000) / 1000);
    at.stands();

    // Probe 8 (same-batch exact match does not block shifted same-artist echo):
    // Track A at S and Track B shifted to S (opposite log_clock) arrive in the
    // SAME batch (both release_hold and late ingest) with both imports at S.
    // Track A claims its exact echo in Tier 0 and no longer reserves B's echo.
    let at = rig();
    let shared_end = T0 - 6 * HOUR; // local wall = utc_s when read as UTC
    let shared_start = shared_end - 240_000;
    // Target is `local` (America/New_York, UTC-5):
    // - Lanternfish logged with wall `shared_end - 5h` -> derived start = `shared_start` (exact).
    // - Paper Kites logged with wall `shared_end` -> derived start = `shared_start + 5h`,
    //   `alt_play_s` (UTC) = `shared_start`.
    let batch = format!(
        "{}{}",
        line(shared_end - 5 * HOUR, 240_000, LANTERN),
        line(shared_end, 240_000, KITES),
    );
    // 8a: release_hold batch
    at.library
        .ingest_device_log(
            &DeviceLogRead {
                target: at.target,
                log: "playback.log",
                bytes: batch.as_bytes(),
                host: at.server,
                clock: None,
                host_zone: Some("America/New_York"),
            },
            &RockboxDriver::default(),
        )
        .unwrap();
    restore(&at);
    at.scrobbled(shared_start, "Lanternfish");
    at.scrobbled(shared_start, "Paper Kites");
    assert!(at.library.release_hold(at.account).unwrap());
    assert_eq!(
        at.library.delivery_counts(at.account).unwrap(),
        [("accepted".to_owned(), 2)]
    );
    assert_eq!(at.plan(), 0);
    at.stands();

    // 8b: late-ingest batch after release_hold
    let at = rig();
    restore(&at);
    at.scrobbled(shared_start, "Lanternfish");
    at.scrobbled(shared_start, "Paper Kites");
    assert!(at.library.release_hold(at.account).unwrap());
    at.clock.set(T0 + HOUR);
    at.library
        .ingest_device_log(
            &DeviceLogRead {
                target: at.target,
                log: "playback.log",
                bytes: batch.as_bytes(),
                host: at.server,
                clock: None,
                host_zone: Some("America/New_York"),
            },
            &RockboxDriver::default(),
        )
        .unwrap();
    assert_eq!(
        at.library.delivery_counts(at.account).unwrap(),
        [("accepted".to_owned(), 2)]
    );
    assert_eq!(at.plan(), 0);
    at.stands();

    // Probe 9 (whole-second end lifetime bound): an import at S with exact
    // 240_000 ms elapsed implies whole-second end `S + 240s` (`.000`), which is
    // rejected when the file was written at `S + 240s + 500 ms` and accepted at
    // `S + 240s`.
    let at = rig();
    let imp_start = T0 - 2 * HOUR;
    let imp_end = imp_start + 240_000;
    at.sql(format!(
        "DROP TRIGGER sync_object_ends_once;
         UPDATE sync_object SET written_at_ms = {} WHERE object_key = '{KITES}'",
        imp_end + 500
    ));
    restore(&at);
    at.scrobbled(imp_start, "Paper Kites");
    assert!(at.library.release_hold(at.account).unwrap());
    at.clock.set(T0 + HOUR);
    at.read_by(at.target, &line(imp_end + HOUR, 240_000, KITES), None);
    assert!(at.library.delivery_counts(at.account).unwrap().is_empty());
    assert_eq!(at.plan(), 1);
    at.stands();

    let at = rig();
    at.sql(format!(
        "DROP TRIGGER sync_object_ends_once;
         UPDATE sync_object SET written_at_ms = {} WHERE object_key = '{KITES}'",
        imp_end
    ));
    restore(&at);
    at.scrobbled(imp_start, "Paper Kites");
    assert!(at.library.release_hold(at.account).unwrap());
    at.clock.set(T0 + HOUR);
    at.read_by(at.target, &line(imp_end + HOUR, 240_000, KITES), None);
    assert_eq!(
        at.library.delivery_counts(at.account).unwrap(),
        [("accepted".to_owned(), 1)]
    );
    assert_eq!(at.plan(), 0);
    at.stands();
}

#[test]
fn readoption_preview_accounts_for_clock_shift_on_shared_play() {
    // Endpoint 1 (forgotten, 'local' NYC) and Endpoint 2 ('utc') share a play
    // at 17:00Z (12:00 local on Endpoint 1, 17:00 utc on Endpoint 2).
    let at = rig();
    let other = Id::from_bytes([0xdc; 16]);
    at.player(2, other, "other-serial");
    at.write_file(2, 1, KITES, T0 - DAY);
    at.sql("UPDATE sync_target SET log_clock = 'utc' WHERE id = 2".into());
    let local_1200 = T0 - 6 * HOUR;
    let utc_1700 = local_1200 + 5 * HOUR;
    let first_log = line(local_1200, 240_000, KITES);
    at.library
        .ingest_device_log(
            &DeviceLogRead {
                target: at.target,
                log: "playback.log",
                bytes: first_log.as_bytes(),
                host: at.server,
                clock: None,
                host_zone: Some("America/New_York"),
            },
            &RockboxDriver::default(),
        )
        .unwrap();
    at.library
        .ingest_device_log(
            &DeviceLogRead {
                target: other,
                log: "playback.log",
                bytes: line(utc_1700, 240_000, KITES).as_bytes(),
                host: at.server,
                clock: None,
                host_zone: Some("Etc/UTC"),
            },
            &RockboxDriver::default(),
        )
        .unwrap();
    assert_eq!(at.plays().len(), 1);
    at.forget(1);

    // Target 3 ('utc') re-adopts Endpoint 1 with a new line at 17:00 UTC.
    // Re-adoption will move Endpoint 1's old line to 12:00Z, leaving Endpoint
    // 2's 17:00Z play free for the new line to join — so preview must report 0
    // to scrobble, matching ingest.
    let adopter = Id::from_bytes([0xdd; 16]);
    at.player(3, adopter, "serial");
    at.sql("UPDATE sync_target SET log_clock = 'utc' WHERE id = 3".into());
    let extended = format!("{first_log}{}", line(utc_1700, 240_000, KITES));
    let sending = Some(SendingTo {
        account: at.account,
        from_ms: 0,
    });
    let preview = at
        .library
        .preview_device_log(
            &DeviceLogRead {
                target: adopter,
                log: "playback.log",
                bytes: extended.as_bytes(),
                host: at.server,
                clock: None,
                host_zone: Some("America/New_York"),
            },
            &RockboxDriver::default(),
            sending,
        )
        .unwrap();
    assert_eq!(preview.to_scrobble, 0);

    let done = at
        .library
        .ingest_device_log(
            &DeviceLogRead {
                target: adopter,
                log: "playback.log",
                bytes: extended.as_bytes(),
                host: at.server,
                clock: None,
                host_zone: Some("America/New_York"),
            },
            &RockboxDriver::default(),
        )
        .unwrap();
    assert!(done.rebound);
    // Old line moved to 12:00Z (1 play), new line joined Endpoint 2's 17:00Z play.
    assert_eq!(at.plays().len(), 2);
    at.stands();
}
