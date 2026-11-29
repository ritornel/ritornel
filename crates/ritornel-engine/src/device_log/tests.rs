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
    // The same, then with the line it was cut in made whole.
    at.clock.set(T0 + MINUTE);
    assert_eq!(at.read(&log), DeviceLogIngested::default());
    at.clock.set(T0 + 2 * MINUTE);
    let grown = format!("{first}{cut}# after it\n");
    assert_eq!(at.read(&grown).lines, 1);
    assert_eq!(
        held(),
        [
            format!("0 {}", first.len()),
            format!("{} {}", first.len(), cut.len() + "# after it\n".len())
        ]
    );
    assert_eq!(
        at.rows("SELECT generation, read_at_ms, clock_agreed FROM device_log_read ORDER BY id"),
        [format!("1 {T0} 1"), format!("1 {} 1", T0 + 2 * MINUTE)]
    );
    assert_eq!(
        at.plays(),
        [
            format!("{} 1 device_wall listened", T0 - HOUR),
            format!("{} 1 device_wall listened", T0 - MINUTE)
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
            format!("{} 1 device_wall listened", T0 - 3 * HOUR),
            format!("{} 1 device_wall listened", T0 - HOUR),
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
            (Some("Salt Road"), None, Some(T0 - HOUR)),
            (Some("Paper Kites"), None, Some(T0 - 3 * HOUR)),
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
            format!("{} 1 device_wall listened", T0 - HOUR),
            "- 1 none listened".to_owned(),
            "- 0 none unknown".to_owned(),
            format!("{} 1 device_wall listened", T0 + MINUTE),
        ]
    );
    // It is still a generation to extend.
    at.clock.set(T0 + 2 * HOUR);
    assert_eq!(at.read(&again), DeviceLogIngested::default());
    // A shorter one is another, though it opens the same, and an empty one
    // is nothing.
    let done = at.read(&format!("# restarted\n{dated}"));
    assert_eq!((done.lines, done.copies), (0, 1));
    assert_eq!(at.read(""), DeviceLogIngested::default());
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
        ("Paper Kites", (T0 - HOUR) / 1000)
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
    at.scrobbled(T0 - HOUR, "Paper Kites");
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
    // No clock was seen at the read, or it was two minutes out.
    for clock in [
        None,
        Some(ClockPair {
            device_ms: T0 + 2 * MINUTE,
            host_ms: T0,
        }),
    ] {
        let at = rig();
        at.read_by(at.target, &line(T0 - HOUR, 240_000, KITES), clock);
        assert_eq!(at.plan(), 0);
        assert_eq!(at.deliveries(), not(SyncDeviceNotSent::ClockUnchecked));
    }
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
    // Thirteen days, to the millisecond.
    let at = rig();
    at.sql("DROP TRIGGER sync_object_ends_once; UPDATE sync_object SET written_at_ms = 1".into());
    let edge = T0 - SEND_WITHIN_MS;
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
            "its player's scrobbling is off, or its clock was not checked",
        ),
        (
            "UPDATE sync_target SET setup = 'forgotten', forgotten_at_ms = 1",
            "its player's scrobbling is off, or its clock was not checked",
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
    at.scrobbled(T0 - HOUR, "Paper Kites");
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
    at.scrobbled(T0 - HOUR, "Paper Kites");
    assert!(at.library.release_hold(at.account).unwrap());
    let sent: Vec<String> = at.due().into_iter().map(|due| due.title).collect();
    assert_eq!(sent, ["Lanternfish"]);
    assert_eq!(at.plays().len(), 2);
    at.stands();
    // Neither was: the log is read again only once the import has run, and
    // by then its clock was not seen.
    let at = rig();
    restore(&at);
    at.scrobbled(T0 - HOUR, "Paper Kites");
    assert!(at.library.release_hold(at.account).unwrap());
    at.clock.set(T0 + HOUR);
    at.read_by(at.target, &log, None);
    assert_eq!(
        at.library.delivery_counts(at.account).unwrap(),
        [("accepted".to_owned(), 1)]
    );
    assert_eq!((at.plan(), at.plays().len()), (0, 2));
    at.stands();
}

#[test]
fn a_zone_set_later_dates_the_plays_again_and_a_correction_moves_one() {
    let at = rig();
    at.read(&format!(
        "{}{}",
        line(T0 - 6 * HOUR, 240_000, KITES),
        line(T0 - HOUR, 240_000, LANTERN)
    ));
    let listener = at.library.default_listener().unwrap().unwrap();
    // The player's clock is New York's, five hours behind: what it wrote an
    // hour ago by UTC would be later than the read.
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
            format!("{} 1 device_wall listened", T0 - HOUR),
            "- 1 none listened".to_owned()
        ]
    );
    at.stands();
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
    for targets in [
        crate::CorrectionTargets::Observations(vec![(endpoint, key)]),
        crate::CorrectionTargets::Window {
            endpoint,
            from_ms: Some(T0 - 2 * HOUR),
            to_ms: None,
            source_item: None,
        },
    ] {
        at.library
            .set_observation_recording(request(), targets, None, None, None)
            .unwrap();
        at.stands();
    }
    assert_eq!(
        at.rows("SELECT count(*) FROM play_event WHERE recording_id IS NULL"),
        ["2"]
    );
    // Nothing unbound is sent.
    assert_eq!(at.plan(), 0);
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
    assert_eq!(log["readAt"], "2026-11-15T21:00:00Z");
    assert_eq!(log["clock"]["agreed"], true);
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
