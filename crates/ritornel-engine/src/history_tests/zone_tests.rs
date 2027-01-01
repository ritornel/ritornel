//! What a listener's time zones move, against plays that are derived from nothing: see
//! "Local dates and zone periods" in docs/internals/history.md.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use ritornel_domain::history::PlayRule;
use ritornel_history::test_helpers::{derived_history, exclude, rebuild_history_between};
use ritornel_store::{InvalidationSet, WriteScope};
use rusqlite::Connection;

use super::device_log_tests::{KITES, LANTERN, Rig, rig_in};
use super::history_store_tests::listen_of;
use super::import_store_tests::stream;
use crate::testing::Scratch;
use crate::{
    Error, Id, LibraryStore, ListenRecord, OsEntropy, SendStamps, SystemClock, WriteRequest,
    ZonePeriodRow,
};

const NOW: i64 = 1_794_776_400_000;
const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;
const OTHER: Id = Id::from_bytes([0xe2; 16]);
/// The clock of the first shows the time on the wall, that of the second UTC.
const PLAYERS: [Id; 2] = [Id::from_bytes([0xd2; 16]), Id::from_bytes([0xd3; 16])];

const ZONES: [&str; 9] = [
    "America/New_York",
    "Europe/Berlin",
    "Asia/Kolkata",
    "Pacific/Auckland",
    // A day apart at the same hour.
    "Pacific/Honolulu",
    "Pacific/Kiritimati",
    "Australia/Lord_Howe",
    "Etc/UTC",
    "UTC",
];

/// When summer time began or ended in New York, Berlin and Auckland, and the end of June.
const TURNS: [i64; 7] = [
    1_772_953_200_000,
    1_774_746_000_000,
    1_775_311_200_000,
    1_782_820_800_000,
    1_790_431_200_000,
    1_792_890_000_000,
    1_793_512_800_000,
];

fn request(method: &'static str) -> WriteRequest {
    WriteRequest {
        method,
        command: None,
        client: None,
    }
}

/// A line of a log: a song of this length that the clock says ended then, played whole.
fn logged(ended_ms: i64, length_ms: i64, path: &str) -> String {
    let ended = ended_ms / 1000;
    format!("{ended}:{length_ms}:{length_ms}:/<HDD0>/{path}\n")
}

/// Numbers that are the same each time.
struct Draw(u64);

impl Draw {
    fn below(&mut self, bound: usize) -> usize {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005);
        self.0 = self.0.wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as usize % bound
    }

    fn one<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len())]
    }

    /// An instant near a turn, often on it.
    fn near(&mut self) -> i64 {
        self.one(&TURNS) + (self.below(29) as i64 - 14) * self.one(&[0, HOUR, 2 * HOUR])
    }
}

struct Lab {
    at: Rig,
    scratch: Scratch,
    listeners: [Id; 2],
    tracks: Vec<(Id, Id, Id)>,
    listens: u8,
    runs: u8,
    logs: [String; 2],
}

/// A library on disk, with two listeners and two players.
fn lab() -> Lab {
    let scratch = Scratch::new();
    let path = scratch.path().join("library.db");
    let at = rig_in(|server, clock, entropy| {
        let made = request("library.create");
        LibraryStore::create(&path, server, made, |_| String::new(), clock, entropy)
    });
    at.sql(format!(
        "INSERT INTO listener (public_uuid, name, rev) VALUES (X'{}', 'other', 1)",
        "e2".repeat(16)
    ));
    for (row, target, files) in [
        (2, PLAYERS[0], &[KITES, LANTERN][..]),
        (3, PLAYERS[1], &[KITES]),
    ] {
        at.player(row, target, &format!("player {row}"));
        for (file, path) in (1..).zip(files) {
            at.write_file(row, file, path, NOW - 300 * DAY);
        }
    }
    at.sql("UPDATE device SET log_clock = 'utc' WHERE id = 3".to_owned());
    let tracks = at.library.read(|connection| {
        let mut all = connection.prepare(
            "SELECT t.public_uuid, si.public_uuid, aa.public_uuid
             FROM placement p JOIN track t ON t.id = p.track_id
             JOIN source_item si ON si.id = p.source_item_id
             JOIN source_item_revision r ON r.id = si.current_revision_id
             JOIN audio_asset aa ON aa.id = r.audio_asset_id ORDER BY si.id",
        )?;
        let id =
            |row: &rusqlite::Row<'_>, at| Ok::<_, rusqlite::Error>(Id::from_bytes(row.get(at)?));
        let all = all.query_map([], |row| Ok((id(row, 0)?, id(row, 1)?, id(row, 2)?)))?;
        Ok(all.collect::<Result<Vec<_>, _>>()?)
    });
    Lab {
        listeners: [
            at.library.history().default_listener().unwrap().unwrap(),
            OTHER,
        ],
        tracks: tracks.unwrap(),
        at,
        scratch,
        listens: 0,
        runs: 0,
        logs: [String::new(), String::new()],
    }
}

/// A listen that comes from a boot which is over, so that it is dated by its own clock.
fn sent(record: &ListenRecord) -> SendStamps {
    SendStamps {
        sent_at_ms: NOW,
        sent_mono_ms: record.started_mono_ms,
        sent_boot: Id::from_bytes([9; 16]),
    }
}

impl Lab {
    fn listen(&mut self, draw: &mut Draw) -> ListenRecord {
        self.listens += 1;
        let who = (draw.one(&self.listeners), self.at.server);
        let track = draw.one(&[0, 0, 1]);
        // One of a few seconds is skipped and does not count.
        let played = draw.one(&[4_000, 170_000, 200_000, 230_000]);
        let (key, start) = (self.listens, self.moment(draw));
        let mut listen = listen_of(key, who, self.tracks[track], track, start, played);
        let zone = draw.below(ZONES.len() + 3);
        listen.zone_name = ZONES.get(zone).map(|zone| (*zone).to_owned());
        if zone == ZONES.len() {
            listen.zone_name = Some("Invented/Harbour".to_owned());
        }
        listen
    }

    /// An instant near a turn, or just that of a play there is, of whatever source: most
    /// often one of the first few, so that several come together.
    fn moment(&self, draw: &mut Draw) -> i64 {
        let near = draw.near();
        let plays = "SELECT event_at_ms FROM play_event WHERE event_at_ms > 1 ORDER BY id";
        let plays = self.at.rows(plays);
        let among = draw.one(&[4, 4, plays.len() + 1]);
        match plays.get(draw.below(among)) {
            Some(play) if draw.below(4) > 0 => play.parse().unwrap(),
            _ => near,
        }
    }

    /// How many instants have plays of one song on different days.
    fn days_apart(&self) -> usize {
        let at_once = "SELECT 1 FROM play_event
             WHERE counts = 1 AND excluded = 0 AND recording_id IS NOT NULL
             GROUP BY listener_id, recording_id, event_at_ms
             HAVING count(DISTINCT local_date_ymd) > 1";
        self.at.rows(at_once).len()
    }

    /// Something comes in, of any source, or a play is set aside.
    fn hears(&mut self, draw: &mut Draw) {
        let library = &self.at.library;
        match draw.below(6) {
            0 | 1 => {
                let listen = self.listen(draw);
                let library = &self.at.library;
                library
                    .history()
                    .ingest_listen(&listen, sent(&listen), None)
                    .unwrap();
            }
            2 => {
                let title = draw.one(&["Paper Kites", "Paper Kites", "Not Here"]);
                self.at.scrobbled(self.moment(draw), title);
            }
            3 => {
                self.runs += 1;
                let streams = (0..1 + draw.below(4))
                    .map(|_| {
                        let title = draw.one(&["Lanternfish", "Paper Kites"]);
                        stream(self.moment(draw), 180_000, title)
                    })
                    .collect();
                let run = Id::from_bytes([self.runs; 16]);
                let applied = library.history().apply_streams(
                    request(crate::APPLY_METHOD),
                    run,
                    streams,
                    "a test".to_owned(),
                );
                applied.unwrap();
                if draw.below(4) == 0 {
                    let undone = library
                        .history()
                        .undo_streams(request(crate::UNDO_METHOD), run);
                    undone.unwrap();
                }
            }
            4 => {
                let player = draw.below(2);
                let began = self.moment(draw);
                let (file, length) = if player == 0 {
                    (draw.one(&[KITES, LANTERN]), 200_000)
                } else {
                    // It ends up to a day after it began, which UTC's dates go by.
                    (KITES, draw.one(&[200_000, 20 * HOUR, 23 * HOUR, 30 * HOUR]))
                };
                let zone = ritornel_domain::history::local_time(began, draw.one(&ZONES));
                let ahead = zone.unwrap().offset_minutes * 60_000;
                let ended = began + length.min(DAY) + if player == 0 { ahead } else { 0 };
                // One in a few is from a clock that fell back, which gives no instant.
                let ended = draw.one(&[ended, ended, ended, 946_685_416_000]);
                self.logs[player] += &logged(ended, length, file);
                // The clock is right, wrong or not given, and is looked at any time.
                self.at
                    .clock
                    .set(draw.one(&[NOW, NOW - DAY, NOW + 5 * DAY]));
                let host_ms = draw.near();
                let clock = (draw.below(3) > 0).then(|| ritornel_device::ClockPair {
                    device_ms: host_ms + draw.one(&[0, -5 * HOUR, 90_000]),
                    host_ms,
                });
                self.at.read_by(PLAYERS[player], &self.logs[player], clock);
                self.at.clock.set(NOW);
            }
            _ => {
                let plays = self.at.rows(
                    "SELECT observation_id FROM play_event_observation WHERE role = 'primary'
                     ORDER BY observation_id",
                );
                if let Some(play) = plays.get(draw.below(plays.len() + 1)) {
                    let play: i64 = play.parse().unwrap();
                    let scoped = request("test.exclude")
                        .scoped(WriteScope::NonCatalog, InvalidationSet::STATS);
                    let written = self.at.library.write(scoped, move |write| {
                        exclude(write, &[play], "a test", None, PlayRule::CURRENT)?;
                        Ok(String::new())
                    });
                    written.unwrap();
                }
            }
        }
    }

    /// Zones that overlap, end, touch, and begin or end just where a play is.
    fn zones(&self, draw: &mut Draw) -> Vec<ZonePeriodRow> {
        let plays = self
            .at
            .rows("SELECT event_at_ms FROM play_event WHERE event_at_ms > 1");
        let border = |draw: &mut Draw| match draw.below(4) {
            0 => None,
            1 => Some(draw.near()),
            _ => plays.get(draw.below(plays.len() + 1)).map(|play| {
                let play: i64 = play.parse().unwrap();
                play + draw.one(&[0, 0, 1, -1])
            }),
        };
        (0..draw.below(5))
            .map(|_| {
                let (one, other) = (border(draw), border(draw));
                // Few end before they begin, which is refused.
                let is_turned = one > other && other.is_some() && draw.below(12) > 0;
                let (from_ms, to_ms) = if is_turned {
                    (other, one)
                } else {
                    (one, other)
                };
                ZonePeriodRow {
                    zone_name: draw.one(&ZONES).to_owned(),
                    from_ms,
                    to_ms,
                }
            })
            .collect()
    }

    fn set(&self, listener: Id, periods: Vec<ZonePeriodRow>) -> Result<i64, Error> {
        let set = self.at.library.history().set_zone_periods(
            request("history.setTimeZones"),
            listener,
            None,
            periods,
            |changed| changed.to_string(),
        );
        set.map(|changed| changed.parse().unwrap())
    }

    /// All that is derived, of the library as it is.
    fn shown(&self) -> Vec<String> {
        derived_rows(&self.scratch.path().join("library.db"))
    }

    /// The same of a copy in which every play was derived from nothing.
    fn afresh(&self) -> Vec<String> {
        let copy = self.scratch.path().join("copy.db");
        copied(&self.scratch.path().join("library.db"), &copy);
        let db = Connection::open(&copy).unwrap();
        db.execute_batch(
            "DELETE FROM play_event_artist; DELETE FROM play_event_observation;
             DELETE FROM play_event; DELETE FROM heard_album; DELETE FROM heard_artist;
             DELETE FROM album_play_totals; UPDATE track SET plays = 0;
             UPDATE release SET plays = 0;
             UPDATE listener_recording_state
             SET plays = 0, last_played_at_ms = NULL, last_played_date_ymd = NULL;",
        )
        .unwrap();
        drop(db);
        let (clock, entropy) = (Arc::new(SystemClock), Arc::new(OsEntropy));
        let library = LibraryStore::open(&copy, self.at.server, clock, entropy).unwrap();
        let rebuilt = library
            .history()
            .rebuild_history(request("history.rebuild"), false, |_| String::new());
        rebuilt.unwrap();
        drop(library);
        derived_rows(&copy)
    }
}

fn copied(from: &Path, to: &Path) {
    let _ = std::fs::remove_file(to);
    let db = Connection::open(from).unwrap();
    db.execute("VACUUM INTO ?1", [to.to_str().unwrap()])
        .unwrap();
}

/// Each row that is derived from the history, with every column that the schema has by now.
/// Only keys and revisions, which each derivation makes anew, are left out or followed.
fn derived_rows(path: &Path) -> Vec<String> {
    const PLAY: &str = "(SELECT hex(public_uuid) FROM play_event WHERE id = t.play_event_id)";
    const ARTIST: &str = "(SELECT coalesce(h.artist_id, h.name_key) FROM heard_artist h
                           WHERE h.id = t.heard_artist_id)";
    const ALBUM: &str = "(SELECT concat_ws('/', h.release_group_id, h.name_key,
                             (SELECT coalesce(a.artist_id, a.name_key) FROM heard_artist a
                              WHERE a.id = h.heard_artist_id))
                          FROM heard_album h WHERE h.id = t.heard_album_id)";
    let db = Connection::open(path).unwrap();
    let mut rows = Vec::new();
    for (table, only) in [
        ("play_event", ""),
        ("play_event_observation", ""),
        ("play_event_artist", ""),
        ("heard_artist", ""),
        ("heard_album", ""),
        ("listener_recording_state", "WHERE plays > 0"),
        ("album_play_totals", "WHERE plays > 0"),
        ("track", "WHERE plays > 0"),
        ("release", "WHERE plays > 0"),
    ] {
        let mut columns = db
            .prepare("SELECT name FROM pragma_table_info(?1)")
            .unwrap();
        let columns: Vec<String> = columns
            .query_map([table], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .filter(|name: &String| {
                let is_key = matches!(&**name, "id" | "rev" | "updated_at_revision");
                // Only how often they were played is derived from the history.
                !is_key && (!matches!(table, "track" | "release") || name == "plays")
            })
            .collect();
        let asked: Vec<&str> = columns
            .iter()
            .map(|name| match &**name {
                "play_event_id" => PLAY,
                "heard_artist_id" => ARTIST,
                "heard_album_id" => ALBUM,
                name => name,
            })
            .collect();
        let key = if matches!(table, "track" | "release") {
            "id, "
        } else {
            ""
        };
        let sql = format!("SELECT {key}{} FROM {table} t {only}", asked.join(", "));
        let mut found = db.prepare(&sql).unwrap();
        let count = found.column_count();
        let mut found = found.query([]).unwrap();
        while let Some(row) = found.next().unwrap() {
            let values = (0..count).map(|at| format!("{:?}", row.get_ref(at).unwrap()));
            rows.push(format!("{table}: {}", values.collect::<Vec<_>>().join(" ")));
        }
    }
    rows.sort();
    rows
}

/// The first rows that only one of these has, for the message of a test that fails.
fn difference(shown: &[String], afresh: &[String]) -> Vec<String> {
    let of = |rows: &[String]| rows.iter().cloned().collect::<BTreeSet<_>>();
    let (shown, afresh) = (of(shown), of(afresh));
    let left = shown.difference(&afresh).map(|row| format!("shown  {row}"));
    let right = afresh.difference(&shown).map(|row| format!("afresh {row}"));
    left.take(4).chain(right.take(4)).collect()
}

/// How many plays differ, by the lines that a rebuild compares.
fn moved(before: &[String], after: &[String]) -> i64 {
    let by_id = |rows: &[String]| -> BTreeMap<String, String> {
        let of = |row: &String| (row.split('|').next().unwrap().to_owned(), row.clone());
        rows.iter().map(of).collect()
    };
    let (before, after) = (by_id(before), by_id(after));
    let ids: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    let differ = ids.iter().filter(|id| before.get(**id) != after.get(**id));
    differ.count() as i64
}

/// One that ends as or before it begins, or two that begin and end alike.
fn is_refused(periods: &[ZonePeriodRow]) -> bool {
    let spans: Vec<_> = periods.iter().map(|of| (of.from_ms, of.to_ms)).collect();
    let is_empty = |(from, to): &(Option<i64>, Option<i64>)| {
        from.zip(*to).is_some_and(|(from, to)| from >= to)
    };
    spans.iter().any(is_empty) || spans.iter().collect::<BTreeSet<_>>().len() < spans.len()
}

#[test]
fn zones_leave_what_plays_derived_from_nothing_would_be() {
    let (mut kept, mut changed_some, mut refused, mut days_apart) = (0, 0, 0, 0);
    for seed in 1..=10 {
        let (mut lab, mut draw) = (lab(), Draw(seed));
        for _ in 0..14 {
            lab.hears(&mut draw);
        }
        for turn in 0..12 {
            let what = format!("seed {seed}, set {turn}");
            for _ in 0..draw.below(3) {
                lab.hears(&mut draw);
            }
            let (listener, periods) = (draw.one(&lab.listeners), lab.zones(&mut draw));
            let before = derived_history(&lab.at.library.history()).unwrap();
            let set = lab.set(listener, periods.clone());
            if is_refused(&periods) {
                assert!(matches!(set, Err(Error::Invalid(_))), "{what}: {set:?}");
                let after = derived_history(&lab.at.library.history()).unwrap();
                assert_eq!(after, before, "{what}");
                refused += 1;
                continue;
            }
            let changed = set.unwrap();
            let after = derived_history(&lab.at.library.history()).unwrap();
            assert_eq!(changed, moved(&before, &after), "{what}: {periods:?}");
            days_apart += lab.days_apart();
            let (shown, afresh) = (lab.shown(), lab.afresh());
            let difference = difference(&shown, &afresh);
            assert!(
                difference.is_empty(),
                "{what}: {periods:?}: {difference:#?}"
            );
            *if changed == 0 {
                &mut kept
            } else {
                &mut changed_some
            } += 1;
        }
        let db = Connection::open(lab.scratch.path().join("library.db")).unwrap();
        let sound: String = db
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap();
        assert_eq!(sound, "ok");
    }
    assert!(
        changed_some > 40 && kept > 3 && refused > 3 && days_apart > 20,
        "{changed_some} moved a play, {kept} none, {refused} refused, {days_apart} instants"
    );
}

/// Some of every source, and zones that move most of it.
fn filled(seed: u64) -> (Lab, Draw) {
    let (mut lab, mut draw) = (lab(), Draw(seed));
    for _ in 0..25 {
        lab.hears(&mut draw);
    }
    (lab, draw)
}

fn zone(name: &str, from_ms: Option<i64>, to_ms: Option<i64>) -> ZonePeriodRow {
    ZonePeriodRow {
        zone_name: name.to_owned(),
        from_ms,
        to_ms,
    }
}

fn assert_as_afresh(lab: &Lab, what: &str) {
    let difference = difference(&lab.shown(), &lab.afresh());
    assert!(difference.is_empty(), "{what}: {difference:#?}");
}

/// It is cut off after some plays were written, those of the players' logs among them.
#[test]
fn set_that_is_cut_off_leaves_all_as_it_was() {
    let (lab, _) = filled(3);
    let listener = lab.listeners[0];
    let zones = || lab.at.library.history().zone_periods_of(listener).unwrap();
    lab.set(listener, vec![zone("Asia/Kolkata", None, Some(TURNS[4]))])
        .unwrap();
    lab.at.sql(
        "CREATE TABLE written (id INTEGER);
         CREATE TRIGGER cut_off BEFORE UPDATE OF local_date_ymd ON play_event_artist BEGIN
           INSERT INTO written VALUES (NEW.id);
           SELECT RAISE(ABORT, 'cut off') WHERE (SELECT count(*) FROM written) > 5;
         END;"
            .to_owned(),
    );
    let (before, zoned) = (lab.shown(), format!("{:?}", zones()));
    let home = || vec![zone("Pacific/Auckland", None, None)];
    assert!(lab.set(listener, home()).is_err());
    assert_eq!(lab.shown(), before);
    assert_eq!(format!("{:?}", zones()), zoned);
    lab.at
        .sql("DROP TRIGGER cut_off; DROP TABLE written;".to_owned());
    assert!(lab.set(listener, home()).unwrap() > 5);
    assert_as_afresh(&lab, "set again");
}

/// A log's play and a scrobble begin at one instant, and a trip ends between that and the
/// end of the song. So the log's was at home, on the 2nd, and the scrobble's still away, on
/// the 1st. Both are the last play, whichever came or was derived last.
#[test]
fn last_day_of_plays_at_one_instant_is_the_later() {
    const BEGAN: i64 = 1_770_008_340_000;
    for is_log_first in [true, false] {
        let lab = lab();
        let home = || zone("Etc/UTC", None, None);
        lab.set(lab.listeners[0], vec![home()]).unwrap();
        let log = logged(BEGAN + 180_000, 180_000, KITES);
        let read = || {
            lab.at.read_by(PLAYERS[0], &log, None);
        };
        if is_log_first {
            read();
        }
        lab.at.scrobbled(BEGAN, "Paper Kites");
        if !is_log_first {
            read();
        }
        let away = zone("America/New_York", None, Some(BEGAN + 60_000));
        let away = ZonePeriodRow {
            from_ms: Some(BEGAN - 10 * DAY),
            ..away
        };
        assert_eq!(lab.set(lab.listeners[0], vec![home(), away]).unwrap(), 1);
        assert_eq!(lab.days_apart(), 1);
        for totals in ["listener_recording_state", "album_play_totals"] {
            let day = format!("SELECT last_played_date_ymd FROM {totals} WHERE plays > 0");
            assert_eq!(lab.at.rows(&day), ["20260202"], "{totals}");
        }
        assert_as_afresh(&lab, "home again");
    }
}

/// The clock shows UTC, so the day goes by when the song began. That is a day before the
/// line at most, and here the listener was away for that moment alone.
#[test]
fn zone_of_the_beginning_of_a_long_play_moves_it() {
    let lab = lab();
    let log = logged(TURNS[3] + DAY, 30 * HOUR, KITES);
    lab.at.read_by(PLAYERS[1], &log, None);
    let away = zone("Pacific/Kiritimati", Some(TURNS[3]), Some(TURNS[3] + 1));
    assert_eq!(lab.set(lab.listeners[0], vec![away]).unwrap(), 1);
    let day = "SELECT event_at_ms, local_date_ymd FROM play_event";
    assert_eq!(lab.at.rows(day), [format!("{} 20260701", TURNS[3])]);
    assert_as_afresh(&lab, "away as it began");
}

/// A new kind that a zone dates has to be in one of the two lists that `rezone` goes by, or
/// its plays keep the dates that they had.
#[test]
fn every_kind_of_observation_is_one_that_zones_are_known_to_move_or_not() {
    let kinds = lab()
        .at
        .rows("SELECT sql FROM sqlite_schema WHERE name = 'history_observation'");
    let kinds = kinds[0].split_once("CHECK (kind IN (").unwrap().1;
    let written_over = "'capture', 'scrobble_import', 'stream_import'";
    let derived_again = "'device_log'";
    let never_dated = "'device_counter', 'adjustment'";
    let known = [written_over, derived_again, never_dated].join(", ");
    assert_eq!(kinds.split_once("))").unwrap().0, known);
}

/// The player's clock showed Berlin's time. Until it is known that the listener was there
/// when the clock was looked at, it is an hour or two off, and a line of that read is less
/// sure, however long ago it was.
#[test]
fn zone_of_a_clock_check_moves_the_lines_of_that_read() {
    let lab = lab();
    let clock = ritornel_device::ClockPair {
        device_ms: TURNS[3] + 2 * HOUR,
        host_ms: TURNS[3],
    };
    let log = logged(TURNS[0], 200_000, KITES);
    lab.at.read_by(PLAYERS[0], &log, Some(clock));
    let sure = || lab.at.rows("SELECT time_precision_ms FROM play_event");
    let before = sure();
    let there = zone("Europe/Berlin", Some(TURNS[3] - DAY), Some(TURNS[3] + DAY));
    assert_eq!(lab.set(lab.listeners[0], vec![there]).unwrap(), 1);
    assert_ne!(sure(), before);
    assert_as_afresh(&lab, "checked in Berlin");
}

/// Whatever the order in which they get the writer, that is held until all have begun.
#[test]
fn what_comes_in_while_a_set_waits_is_dated_by_it() {
    for seed in 1..=6 {
        let (mut lab, mut draw) = filled(seed);
        let listens: Vec<ListenRecord> = (0..4).map(|_| lab.listen(&mut draw)).collect();
        let scrobbles: Vec<i64> = (0..4).map(|_| draw.near()).collect();
        let streams = (0..4)
            .map(|_| stream(draw.near(), 180_000, "Paper Kites"))
            .collect::<Vec<_>>();
        let log = lab.logs[0].clone() + &logged(draw.near(), 200_000, KITES);
        let lab = &lab;
        let library = &lab.at.library;
        let begun = std::sync::Barrier::new(6);
        let (held, holds) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let begin = || begun.wait();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let scoped =
                    request("test.hold").scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
                let written = library.write(scoped, move |_| {
                    held.send(()).unwrap();
                    let _ = released.recv();
                    Ok(String::new())
                });
                written.unwrap();
            });
            holds.recv().unwrap();
            scope.spawn(|| {
                begin();
                let periods = vec![
                    zone("Europe/Berlin", None, None),
                    zone("Pacific/Kiritimati", Some(TURNS[2]), Some(TURNS[5])),
                ];
                lab.set(lab.listeners[0], periods).unwrap();
            });
            scope.spawn(|| {
                begin();
                lab.set(lab.listeners[1], vec![zone("Asia/Kolkata", None, None)])
                    .unwrap();
            });
            scope.spawn(|| {
                begin();
                for listen in &listens {
                    library
                        .history()
                        .ingest_listen(listen, sent(listen), None)
                        .unwrap();
                }
            });
            scope.spawn(|| {
                begin();
                for at in &scrobbles {
                    lab.at.scrobbled(*at, "Lanternfish");
                }
                let applied = library.history().apply_streams(
                    request(crate::APPLY_METHOD),
                    Id::from_bytes([0xf0; 16]),
                    streams,
                    "a test".to_owned(),
                );
                applied.unwrap();
            });
            scope.spawn(|| {
                begin();
                lab.at.read_by(PLAYERS[0], &log, None);
            });
            begin();
            release.send(()).unwrap();
        });
        assert_as_afresh(lab, &format!("seed {seed}"));
    }
}

/// A rebuild works from what was there when it began, and a set may come in between.
#[test]
fn set_during_a_rebuild_is_kept() {
    for seed in 1..=4 {
        let (lab, _) = filled(seed);
        let asked = request("history.rebuild");
        let sets = std::cell::Cell::new(0);
        let set = |history: &crate::History<'_>, attempt: usize| {
            // The first attempt is 1, and begins again for the first set, as the second does
            // for the other.
            let zones = ["Asia/Kolkata", "Pacific/Honolulu"];
            let Some(name) = attempt.checked_sub(1).and_then(|at| zones.get(at)) else {
                return Ok(());
            };
            let periods = vec![zone(name, Some(TURNS[1]), None)];
            let asked = request("history.setTimeZones");
            sets.set(sets.get() + 1);
            history
                .set_zone_periods(asked, lab.listeners[0], None, periods, |_| String::new())
                .map(drop)
        };
        rebuild_history_between(
            &lab.at.library.history(),
            asked,
            PlayRule::CURRENT,
            |_| String::new(),
            set,
        )
        .unwrap();
        assert_eq!(sets.get(), 2, "seed {seed}");
        assert_as_afresh(&lab, &format!("seed {seed}"));
    }
}

/// The export, the year's chart and this day in other years.
#[test]
fn what_reads_local_dates_reads_what_a_set_wrote() {
    let (lab, mut draw) = filled(5);
    for turn in 0..6 {
        let listener = lab.listeners[turn % 2];
        let _ = lab.set(listener, lab.zones(&mut draw));
        lab.afresh();
        let (clock, entropy) = (Arc::new(SystemClock), Arc::new(OsEntropy));
        let copy = lab.scratch.path().join("copy.db");
        let copy = LibraryStore::open(&copy, lab.at.server, clock, entropy).unwrap();
        let read = |library: &LibraryStore| {
            let history = library.history();
            let today = crate::Today {
                year: 2026,
                month: 11,
                date: 20_261_115,
                now_ms: NOW,
            };
            let days = TURNS.map(|at| {
                ritornel_domain::history::local_time(at, "Etc/UTC")
                    .unwrap()
                    .month_day
            });
            let plays = days.map(|day| {
                let plays = history.plays_on_this_day(listener, day, NOW).unwrap();
                format!("{plays:?}")
            });
            let into = Scratch::new();
            history.export_record(into.path(), NOW).unwrap();
            let mut files: Vec<_> = std::fs::read_dir(into.path())
                .unwrap()
                .map(|file| file.unwrap().path())
                .collect();
            files.sort();
            let files = files.iter().map(|file| {
                let text = std::fs::read_to_string(file).unwrap();
                let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
                // The plays have an order of their own, also where two are of one instant.
                if file.ends_with("plays.csv") {
                    let numbered = lines.iter().enumerate();
                    lines = numbered.map(|(at, line)| format!("{at}: {line}")).collect();
                }
                lines.sort_unstable();
                (file.file_name().unwrap().to_owned(), lines.join("\n"))
            });
            let mut stream = history.history_stream(listener, today).unwrap();
            // To derive the copy afresh took revisions of its own.
            stream.library_revision = 0;
            let mut read: Vec<String> = plays.into();
            read.push(format!("{stream:?}"));
            for (name, text) in files {
                read.extend(text.lines().map(|line| format!("{name:?}: {line}")));
            }
            read
        };
        let difference = difference(&read(&lab.at.library), &read(&copy));
        assert!(difference.is_empty(), "set {turn}: {difference:#?}");
    }
}
