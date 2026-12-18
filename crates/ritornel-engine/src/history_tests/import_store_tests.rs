//! Plays another service reported, against the invented album of the
//! player's tests: the ingest of a batch and its cursor, matching, the
//! report, the loves, and dates by the listener's zone.

use std::sync::Arc;

use ritornel_history::test_helpers::{
    DUPLICATE_NOTE, derived_history, match_account_in_write, match_subjects_in_write, provider_key,
    rebuild_history_by,
};
use ritornel_source::{Batch, Identifiers, ImportRecord, Love, Span, TrackText};
use ritornel_store::{InvalidationSet, WriteScope};

use ritornel_playback::test_helpers::{ALBUM, Track};

fn catalog(library: &LibraryStore, server: Id, tracks: &[Track]) -> (Vec<Id>, Vec<i64>) {
    ritornel_playback::test_helpers::try_catalog(library, server, tracks).unwrap()
}
use crate::testing::{CountingEntropy, FixedClock};
use crate::{
    Error, Id, LibraryStore, LoveRow, Observations, ServerStore, WriteRequest, ZonePeriodRow,
};

/// 2026-11-15 21:00:00 UTC.
const T0: i64 = 1_794_776_400_000;
const HOUR: i64 = 3_600_000;

pub(crate) struct Rig {
    pub(crate) library: LibraryStore,
    pub(crate) account: Id,
    pub(crate) appearances: Vec<Id>,
}

pub(crate) fn rig() -> Rig {
    let clock = Arc::new(FixedClock::at(T0));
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
        clock,
        entropy,
    )
    .unwrap();
    let (appearances, _) = catalog(&library, server.server_id, &ALBUM);
    let account = library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    Rig {
        library,
        account,
        appearances,
    }
}

/// A scrobble at `at_ms` of `title`, by `artist`, on the invented album.
pub(crate) fn record(at_ms: i64, artist: &str, title: &str, ordinal: u8) -> ImportRecord {
    let mut key = at_ms.to_be_bytes().to_vec();
    key.extend_from_slice(title.as_bytes());
    key.push(ordinal);
    ImportRecord {
        source_key: key,
        played_at_ms: at_ms,
        track: TrackText {
            artist: artist.to_owned(),
            album: Some("Tin Weather".to_owned()),
            title: title.to_owned(),
        },
        ids: Identifiers::default(),
        payload_json: format!("{{\"name\":\"{title}\",\"ordinal\":{ordinal}}}"),
    }
}

pub(crate) fn batch(records: Vec<ImportRecord>, from_ms: i64, to_ms: i64) -> Batch {
    Batch {
        records,
        span: Span { from_ms, to_ms },
        cursor: format!("{{\"readBefore\":{}}}", to_ms / 1000),
    }
}

impl Rig {
    pub(crate) fn ingest(&self, batch: &Batch) -> ritornel_source::Stored {
        self.read(batch, false)
    }

    /// Takes in a batch as a read that is full or not does.
    fn read(&self, batch: &Batch, full: bool) -> ritornel_source::Stored {
        match self
            .library
            .history()
            .ingest(Observations::Imports {
                account: self.account,
                batch,
                full,
            })
            .unwrap()
        {
            crate::IngestOutcome::Imports(stored) => stored,
            crate::IngestOutcome::Listen(_) => unreachable!(),
        }
    }

    fn revision(&self) -> i64 {
        self.library.meta().unwrap().revision
    }

    fn one(&self, sql: &str) -> String {
        let sql = sql.to_owned();
        self.library
            .read(move |connection| {
                Ok(connection.query_row(&sql, [], |row| {
                    Ok(match row.get_ref(0)? {
                        rusqlite::types::ValueRef::Null => "-".to_owned(),
                        rusqlite::types::ValueRef::Integer(n) => n.to_string(),
                        rusqlite::types::ValueRef::Text(t) => {
                            String::from_utf8_lossy(t).into_owned()
                        }
                        other => format!("{other:?}"),
                    })
                })?)
            })
            .unwrap()
    }
}

fn first_batch() -> Batch {
    batch(
        vec![
            record(T0 - 3 * HOUR, "Moss Arcade", "Paper Kites", 0),
            record(T0 - 3 * HOUR, "Moss Arcade", "Paper Kites", 1),
            record(T0 - 2 * HOUR, "moss arcade", "LANTERNFISH", 0),
            record(T0 - HOUR, "Somebody Else", "Not Here", 0),
            record(T0 - HOUR + 1000, "Moss Arcade", "Salt Road (Live)", 0),
        ],
        T0 - 4 * HOUR,
        T0,
    )
}

#[test]
fn a_batch_is_stored_with_its_cursor_and_a_second_reading_writes_nothing() {
    let rig = rig();
    let first = first_batch();
    let before = rig.revision();
    let stored = rig.ingest(&first);
    assert_eq!((stored.new, stored.gone), (5, 0));
    assert_eq!(rig.revision(), before + 1, "one batch, one transaction");
    assert_eq!(
        rig.library
            .history()
            .history_cursor(rig.account)
            .unwrap()
            .as_deref(),
        Some(first.cursor.as_str())
    );
    assert_eq!(
        rig.one("SELECT count(*) FROM history_observation WHERE kind = 'scrobble_import'"),
        "5"
    );
    // Two identical plays in one second are two plays.
    assert_eq!(
        rig.one("SELECT count(*) FROM play_event WHERE count_basis = 'source_verdict'"),
        "5"
    );
    // Four distinct tracks, each a text-only item; identical text is one.
    assert_eq!(
        rig.one("SELECT count(*) FROM source_item WHERE item_kind = 'scrobble_subject'"),
        "4"
    );

    let again = rig.revision();
    let stored = rig.ingest(&first);
    assert_eq!((stored.new, stored.gone), (0, 0));
    assert_eq!(rig.revision(), again, "nothing new, nothing written");

    // A reading that no longer has one says so, and removes nothing.
    let mut fewer = first_batch();
    fewer.records.remove(3);
    let stored = rig.ingest(&fewer);
    assert_eq!((stored.new, stored.gone), (0, 1));
    assert_eq!(rig.revision(), again);
}

#[test]
fn a_scrobble_whose_album_was_filled_in_later_stays_one_play() {
    let rig = rig();
    // A scrobble's key hashes its album, so the same scrobble read again
    // with its album filled in comes with another key.
    let read = |album: Option<&str>, ordinal: u8| {
        let mut scrobble = record(T0 - 3 * HOUR, "Moss Arcade", "Paper Kites", ordinal);
        scrobble.track.album = album.map(str::to_owned);
        scrobble
            .source_key
            .extend_from_slice(album.unwrap_or("-").as_bytes());
        scrobble
    };
    let span = |records| batch(records, T0 - 4 * HOUR, T0);
    let counted = "SELECT count(*) FROM play_event WHERE counts = 1 AND excluded = 0";
    let imports = "SELECT count(*) FROM history_observation WHERE kind = 'scrobble_import'";
    assert_eq!(rig.ingest(&span(vec![read(None, 0)])).new, 1);
    assert_eq!(rig.one(counted), "1");

    // Read again with its album: it is the scrobble stored, and nothing
    // is written, by an incremental read or a full one.
    let revision = rig.revision();
    let filled = span(vec![read(Some("Tin Weather"), 0)]);
    for full in [false, true] {
        let stored = rig.read(&filled, full);
        assert_eq!((stored.new, stored.gone, stored.set_aside), (0, 0, 0));
    }
    assert_eq!(rig.revision(), revision);
    assert_eq!(
        (rig.one(counted), rig.one(imports)),
        ("1".into(), "1".into())
    );

    // A second play of it in that second, beside the first still listed,
    // is a play of its own.
    let both = span(vec![read(None, 0), read(Some("Tin Weather"), 0)]);
    assert_eq!(rig.ingest(&both).new, 1);
    assert_eq!(rig.one(counted), "2");
}

#[test]
fn a_shifted_reads_duplicate_listed_again_is_no_scrobble_with_its_album_filled_in() {
    let rig = rig();
    let at = T0 - 3 * HOUR;
    let scrobble = |album: &str, ordinal: u8| {
        let mut scrobble = record(at, "Moss Arcade", "Paper Kites", ordinal);
        scrobble.track.album = Some(album.to_owned());
        scrobble.source_key.extend_from_slice(album.as_bytes());
        scrobble
    };
    let span = |records| batch(records, T0 - 4 * HOUR, T0);
    let counted = "SELECT count(*) FROM play_event WHERE counts = 1 AND excluded = 0";
    // A read whose pages shifted stored one scrobble twice, and missed one
    // of the same track on another album.
    rig.ingest(&span(vec![
        scrobble("Tin Weather", 0),
        scrobble("Tin Weather", 1),
    ]));
    // A full read sets the second aside, and stores the one it missed.
    let stored = rig.read(
        &span(vec![scrobble("Tin Weather", 0), scrobble("Salt Road", 0)]),
        true,
    );
    assert_eq!((stored.new, stored.set_aside), (1, 1));
    assert_eq!(rig.one(counted), "2");

    // The duplicate's key listed again is the import set aside, held
    // already, and is never taken for the other album's scrobble: nothing
    // is lost, nothing is counted twice, and a new track beside it is
    // stored.
    let mut again = vec![scrobble("Tin Weather", 0), scrobble("Tin Weather", 1)];
    again.push(record(T0 - 2 * HOUR, "Moss Arcade", "Lanternfish", 0));
    let stored = rig.ingest(&span(again.clone()));
    assert_eq!(stored.new, 1);
    assert_eq!(rig.one(counted), "3");
    // A full read lifts the duplicate, which the source lists again.
    let stored = rig.read(&span(again), true);
    assert_eq!((stored.new, stored.set_aside), (0, 0));
    assert_eq!(rig.one(counted), "4");
}

#[test]
fn a_full_read_sets_aside_a_scrobble_an_earlier_read_stored_twice() {
    let rig = rig();
    // An earlier read whose pages shifted between requests: Paper Kites
    // twice in its second, Lanternfish not at all.
    let shifted = batch(
        vec![
            record(T0 - 3 * HOUR, "Moss Arcade", "Paper Kites", 0),
            record(T0 - 3 * HOUR, "Moss Arcade", "Paper Kites", 1),
            record(T0 - HOUR, "Somebody Else", "Not Here", 0),
        ],
        T0 - 4 * HOUR,
        T0,
    );
    rig.ingest(&shifted);
    // What the source holds: one Paper Kites, and Lanternfish in the same
    // second. Not Here is gone from it altogether.
    let held = batch(
        vec![
            record(T0 - 3 * HOUR, "Moss Arcade", "Paper Kites", 0),
            record(T0 - 3 * HOUR, "moss arcade", "LANTERNFISH", 0),
        ],
        T0 - 4 * HOUR,
        T0,
    );
    let counted = "SELECT count(*) FROM play_event WHERE excluded = 0";
    let corrections = format!(
        "SELECT count(*) FROM history_adjustment WHERE verb = 'exclude' AND note = '{}'",
        DUPLICATE_NOTE
    );

    // A read that is not full stores what is new and sets nothing aside.
    let stored = rig.ingest(&held);
    assert_eq!((stored.new, stored.gone, stored.set_aside), (1, 2, 0));
    assert_eq!(rig.one(counted), "4");

    // A full read sets the second Paper Kites aside, and nothing else: Not
    // Here is gone, and no record of the same track and time is left.
    let stored = rig.read(&held, true);
    assert_eq!((stored.new, stored.gone, stored.set_aside), (0, 2, 1));
    assert_eq!(rig.one(counted), "3");
    assert_eq!(rig.one(&corrections), "1");
    assert_eq!(
        rig.one("SELECT count(*) FROM history_observation WHERE kind = 'scrobble_import'"),
        "4",
        "nothing is removed"
    );
    let set_aside: Vec<u8> = rig
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT r.raw_zstd FROM history_adjustment_target t
                 JOIN history_observation_raw r ON r.observation_id = t.target_observation_id",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(
        ritornel_store::history_record::unpack_raw(&set_aside).unwrap(),
        br#"{"name":"Paper Kites","ordinal":1}"#
    );

    // Again: already set aside, so nothing is written.
    let revision = rig.revision();
    assert_eq!(rig.read(&held, true).set_aside, 0);
    assert_eq!(rig.revision(), revision);

    // Revoked by the owner, it counts again, and a full read leaves it be.
    let correction = rig.one(
        "SELECT hex(o.external_key) FROM history_observation o
         JOIN history_adjustment c ON c.observation_id = o.id",
    );
    let correction: Id = format!(
        "{}-{}-{}-{}-{}",
        &correction[0..8],
        &correction[8..12],
        &correction[12..16],
        &correction[16..20],
        &correction[20..32]
    )
    .to_lowercase()
    .parse()
    .unwrap();
    let revoke = |correction| {
        rig.library
            .history()
            .revoke_correction(
                WriteRequest {
                    method: "history.revoke",
                    command: None,
                    client: None,
                },
                correction,
                None,
            )
            .unwrap()
            .1
    };
    let revocation = revoke(correction);
    assert_eq!(rig.one(counted), "4");
    assert_eq!(rig.read(&held, true).set_aside, 0);
    assert_eq!(rig.one(counted), "4");

    // The revocation revoked in turn: set aside again, and lifted when the
    // source lists it again.
    revoke(revocation);
    assert_eq!(rig.one(counted), "3");
    let mut listed = held.clone();
    listed
        .records
        .push(record(T0 - 3 * HOUR, "Moss Arcade", "Paper Kites", 1));
    rig.read(&listed, true);
    assert_eq!(rig.one(counted), "4");
}

#[test]
fn a_full_read_sets_aside_a_second_copy_that_a_stream_joined() {
    let rig = rig();
    apply(&rig, 1, vec![stream(T0 - 3 * HOUR, 200_000, "Paper Kites")]);
    // A read whose pages shifted stored Paper Kites twice, and the stream
    // took both: one as its own and one as a second report.
    rig.ingest(&batch(
        vec![
            record(T0 - 3 * HOUR, "Moss Arcade", "Paper Kites", 0),
            record(T0 - 3 * HOUR, "Moss Arcade", "Paper Kites", 1),
        ],
        T0 - 4 * HOUR,
        T0,
    ));
    let joined =
        "SELECT count(*) FROM play_event_observation WHERE joined_by IN ('start', 'during')";
    assert_eq!(rig.one(joined), "2");
    // The source lists one, and Lanternfish in the same second, so a full
    // read sets the other aside, and the stream's play keeps the one listed.
    let held = batch(
        vec![
            record(T0 - 3 * HOUR, "Moss Arcade", "Paper Kites", 0),
            record(T0 - 3 * HOUR, "Moss Arcade", "Lanternfish", 0),
        ],
        T0 - 4 * HOUR,
        T0,
    );
    assert_eq!(rig.read(&held, true).set_aside, 1);
    assert_eq!(rig.one(joined), "1");
    assert_eq!(
        rig.one("SELECT count(*) FROM play_event WHERE excluded = 0 AND counts = 1"),
        "2"
    );
    assert_eq!(rebuild_changes(&rig), "0");
}

#[test]
fn a_full_read_keeps_a_repeat_deleted_at_the_source_and_lifts_one_listed_again() {
    let rig = rig();
    let counted = "SELECT count(*) FROM play_event WHERE excluded = 0";
    // One read stored Paper Kites twice and Lanternfish in one second, as
    // the source listed them. Then one Paper Kites was deleted there: the
    // second holds fewer now, which is not the shape of a shifted read.
    let at = T0 - 3 * HOUR;
    rig.ingest(&batch(
        vec![
            record(at, "Moss Arcade", "Paper Kites", 0),
            record(at, "Moss Arcade", "Paper Kites", 1),
            record(at, "moss arcade", "LANTERNFISH", 0),
        ],
        T0 - 4 * HOUR,
        T0,
    ));
    let deleted = batch(
        vec![
            record(at, "Moss Arcade", "Paper Kites", 0),
            record(at, "moss arcade", "LANTERNFISH", 0),
        ],
        T0 - 4 * HOUR,
        T0,
    );
    assert_eq!(rig.read(&deleted, true).set_aside, 0);
    assert_eq!(rig.one(counted), "3");

    // In another second, a shifted read: Salt Road twice, Not Here missed.
    // A full read sets one aside. Later the source lists a second Salt
    // Road under the key set aside, as a scrobble added there would be:
    // the next full read lifts it.
    let later = T0 - HOUR;
    rig.ingest(&batch(
        vec![
            record(later, "Moss Arcade", "Salt Road (Live)", 0),
            record(later, "Moss Arcade", "Salt Road (Live)", 1),
        ],
        later,
        later + 1000,
    ));
    let shifted_back = batch(
        vec![
            record(later, "Moss Arcade", "Salt Road (Live)", 0),
            record(later, "Somebody Else", "Not Here", 0),
        ],
        later,
        later + 1000,
    );
    let stored = rig.read(&shifted_back, true);
    assert_eq!((stored.new, stored.set_aside), (1, 1));
    assert_eq!(rig.one(counted), "5");
    let added = batch(
        vec![
            record(later, "Moss Arcade", "Salt Road (Live)", 0),
            record(later, "Moss Arcade", "Salt Road (Live)", 1),
            record(later, "Somebody Else", "Not Here", 0),
        ],
        later,
        later + 1000,
    );
    assert_eq!(rig.read(&added, true).set_aside, 0);
    assert_eq!(rig.one(counted), "6");
    assert_eq!(
        rig.one("SELECT count(*) FROM history_adjustment WHERE verb = 'revoke'"),
        "1"
    );
    // And it stays lifted.
    let revision = rig.revision();
    assert_eq!(rig.read(&added, true).set_aside, 0);
    assert_eq!(rig.revision(), revision);
}

#[test]
fn a_full_read_never_leaves_fewer_counted_than_the_source_lists() {
    let rig = rig();
    let at = T0 - 3 * HOUR;
    rig.ingest(&batch(
        vec![
            record(at, "Moss Arcade", "Paper Kites", 0),
            record(at, "Moss Arcade", "Paper Kites", 1),
        ],
        T0 - 4 * HOUR,
        T0,
    ));
    // The first copy is already left out, by a correction of the owner's.
    let first = rig.one("SELECT min(id) FROM history_observation WHERE kind = 'scrobble_import'");
    let first: i64 = first.parse().unwrap();
    rig.library
        .write(
            WriteRequest {
                method: "test.exclude",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                ritornel_history::test_helpers::exclude(
                    write,
                    &[first],
                    "the owner's",
                    None,
                    ritornel_domain::history::PlayRule::CURRENT,
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    // A shifted read's shape, but the copy the source does not list is the
    // one that still counts: it stays.
    let held = batch(
        vec![
            record(at, "Moss Arcade", "Paper Kites", 0),
            record(at, "moss arcade", "LANTERNFISH", 0),
        ],
        T0 - 4 * HOUR,
        T0,
    );
    assert_eq!(rig.read(&held, true).set_aside, 0);
    assert_eq!(
        rig.one("SELECT count(*) FROM play_event WHERE excluded = 0"),
        "2"
    );
}

#[test]
fn a_scrobble_binds_only_on_a_confident_match_and_the_report_lists_the_doubtful() {
    let rig = rig();
    rig.ingest(&first_batch());
    // Paper Kites twice and Lanternfish bind, whatever the case; the live
    // version of Salt Road is near and not the same; the stranger is absent.
    assert_eq!(
        rig.one("SELECT count(*) FROM play_event WHERE recording_id IS NOT NULL"),
        "3"
    );
    assert_eq!(
        rig.one("SELECT group_concat(method) FROM placement WHERE method = 'scrobble_text'"),
        "scrobble_text,scrobble_text"
    );
    let report = rig
        .library
        .history()
        .import_report(rig.account, 10)
        .unwrap();
    assert_eq!(
        (report.imported, report.plays, report.matched_plays),
        (5, 5, 3)
    );
    assert_eq!((report.tracks, report.matched_tracks), (4, 2));
    assert_eq!((report.doubtful_tracks, report.doubtful_plays), (1, 1));
    assert_eq!((report.absent_tracks, report.absent_plays), (1, 1));
    assert_eq!(report.doubtful[0].title, "Salt Road (Live)");
    assert_eq!(report.doubtful[0].doubt, "near");
    assert_eq!(
        report.doubtful[0].candidates,
        vec![(Some("Salt Road".to_owned()), Some("Moss Arcade".to_owned()))]
    );
    assert_eq!(report.first_ms, Some(T0 - 3 * HOUR));
    // Nothing more binds when matched again: the library has not changed.
    let before = rig.revision();
    assert_eq!(
        rig.library
            .history()
            .match_library_for(rig.account)
            .unwrap(),
        0
    );
    assert_eq!(rig.revision(), before);
}

#[test]
fn an_imported_play_is_dated_in_the_zone_the_listener_was_in_then() {
    let rig = rig();
    // 2009-06-30 23:30 UTC: 1 July in Helsinki, 30 June in New York.
    let at = 1_246_404_600_000;
    rig.ingest(&batch(
        vec![record(at, "Moss Arcade", "Paper Kites", 0)],
        at,
        at + 1000,
    ));
    let date = || rig.one("SELECT local_date_ymd FROM play_event");
    assert_eq!(date(), "-", "no zone known, no local date");
    let listener = rig.library.history().default_listener().unwrap().unwrap();
    let set = |periods: Vec<ZonePeriodRow>| {
        rig.library
            .history()
            .set_zone_periods(
                WriteRequest {
                    method: "history.setTimeZones",
                    command: None,
                    client: None,
                },
                listener,
                None,
                periods,
                |changed| changed.to_string(),
            )
            .unwrap()
    };
    let home = ZonePeriodRow {
        zone_name: "America/New_York".to_owned(),
        from_ms: None,
        to_ms: None,
    };
    assert_eq!(set(vec![home.clone()]), "1");
    assert_eq!(date(), "20090630");
    let trip = ZonePeriodRow {
        zone_name: "Europe/Helsinki".to_owned(),
        from_ms: crate::start_of_day_ms(20_090_601, "Europe/Helsinki"),
        to_ms: crate::start_of_day_ms(20_090_801, "Europe/Helsinki"),
    };
    assert_eq!(set(vec![home, trip.clone()]), "1");
    assert_eq!(date(), "20090701");
    assert_eq!(
        rig.library
            .history()
            .zone_periods_of(listener)
            .unwrap()
            .periods
            .len(),
        2
    );
    let derived = derived_history(&rig.library.history()).unwrap();
    rig.library
        .history()
        .rebuild_history(
            WriteRequest {
                method: "history.rebuild",
                command: None,
                client: None,
            },
            false,
            |_| String::new(),
        )
        .unwrap();
    assert_eq!(derived_history(&rig.library.history()).unwrap(), derived);
    let refused = rig.library.history().set_zone_periods(
        WriteRequest {
            method: "history.setTimeZones",
            command: None,
            client: None,
        },
        listener,
        None,
        vec![ZonePeriodRow {
            zone_name: "Mars/Olympus".to_owned(),
            ..trip
        }],
        |_| String::new(),
    );
    assert!(matches!(refused, Err(Error::Invalid(_))), "{refused:?}");
}

#[test]
fn loves_tell_ratings_alone() {
    let rig = rig();
    let loves = [Love {
        artist: "Moss Arcade".to_owned(),
        title: "Lanternfish".to_owned(),
        loved_at_ms: T0 - HOUR,
    }];
    let told = crate::testing::told(&rig.library);
    let replace = || {
        rig.library
            .history()
            .replace_loves(rig.account, &loves)
            .unwrap();
        told.since()
    };
    let ratings = vec![ritornel_contract::LibraryChange::Ratings];
    assert_eq!(replace(), [("history.loves", ratings)]);
    // The same list writes nothing.
    assert_eq!(replace(), []);
}

#[test]
fn time_zones_tell_plays_alone() {
    let rig = rig();
    let listener = rig.library.history().default_listener().unwrap().unwrap();
    let told = crate::testing::told(&rig.library);
    let home = ZonePeriodRow {
        zone_name: "America/New_York".to_owned(),
        from_ms: None,
        to_ms: None,
    };
    let request = WriteRequest {
        method: "history.setTimeZones",
        command: None,
        client: None,
    };
    rig.library
        .history()
        .set_zone_periods(request, listener, None, vec![home], |_| String::new())
        .unwrap();
    let stats = vec![ritornel_contract::LibraryChange::Stats];
    assert_eq!(told.since(), [("history.setTimeZones", stats)]);
}

#[test]
fn the_loved_tracks_follow_the_list_and_show_on_the_track() {
    let rig = rig();
    let loves = vec![
        Love {
            artist: "Moss Arcade".to_owned(),
            title: "Lanternfish".to_owned(),
            loved_at_ms: T0 - 100 * HOUR,
        },
        Love {
            artist: "Somebody Else".to_owned(),
            title: "Not Here".to_owned(),
            loved_at_ms: T0 - 50 * HOUR,
        },
    ];
    let stored = rig
        .library
        .history()
        .replace_loves(rig.account, &loves)
        .unwrap();
    assert_eq!((stored.loved, stored.new, stored.cleared), (2, 2, 0));
    let lanternfish = rig.appearances[1];
    let shown = rig
        .library
        .history()
        .track_detail(lanternfish)
        .unwrap()
        .unwrap();
    assert_eq!(shown.title.as_deref(), Some("Lanternfish"));
    assert_eq!(
        shown.loves,
        vec![LoveRow {
            by: "lastfm:someone".to_owned(),
            at_ms: T0 - 100 * HOUR
        }]
    );

    let before = rig.revision();
    let stored = rig
        .library
        .history()
        .replace_loves(rig.account, &loves)
        .unwrap();
    assert_eq!((stored.new, stored.cleared), (0, 0));
    assert_eq!(rig.revision(), before, "the same list writes nothing");

    let before_input_rev: i64 = rig
        .library
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT history_input_revision FROM library_meta WHERE id = 1",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    let stored = rig
        .library
        .history()
        .replace_loves(rig.account, &loves[1..])
        .unwrap();
    assert_eq!((stored.new, stored.cleared), (0, 1));
    let after_input_rev: i64 = rig
        .library
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT history_input_revision FROM library_meta WHERE id = 1",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(after_input_rev, rig.revision());
    assert!(after_input_rev > before_input_rev);
    let shown = rig
        .library
        .history()
        .track_detail(lanternfish)
        .unwrap()
        .unwrap();
    assert!(shown.loves.is_empty());
    // The rows are kept: a love and the row that took it away.
    assert_eq!(
        rig.one("SELECT count(*) FROM listener_rating WHERE kind = 'love'"),
        "3"
    );
    let report = rig
        .library
        .history()
        .import_report(rig.account, 10)
        .unwrap();
    assert_eq!((report.loved, report.loved_matched), (1, 0));
}

impl Rig {
    /// Binds the subject of this text to the appearance of `title`, as
    /// another matcher or the owner would.
    fn force(&self, text: (&str, &str, &str), title: &str, actor: &'static str) {
        let (artist, album, scrobbled) = text;
        let key = provider_key(artist, Some(album), scrobbled);
        let title = title.to_owned();
        self.library
            .write(
                WriteRequest {
                    method: "test.force",
                    command: None,
                    client: None,
                }
                .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
                move |write| {
                    let connection = write.connection();
                    let item: i64 = connection.query_row(
                        "SELECT id FROM source_item WHERE provider_key = ?1",
                        [&key],
                        |row| row.get(0),
                    )?;
                    let (recording, appearance): (i64, i64) = connection.query_row(
                        "SELECT recording_id, id FROM track WHERE display_title = ?1",
                        [&title],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )?;
                    connection.execute(
                        "INSERT OR REPLACE INTO placement
                           (source_item_id, recording_id, track_id, method, by_user, rev)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        (
                            item,
                            recording,
                            appearance,
                            if actor == "resolver" {
                                "scrobble_text"
                            } else {
                                "user"
                            },
                            actor != "resolver",
                            write.rev(),
                        ),
                    )?;
                    connection.execute(
                        "UPDATE source_item SET current_recording_id = ?2 WHERE id = ?1",
                        (item, recording),
                    )?;
                    ritornel_history::test_helpers::rebind(write)?;
                    Ok(String::new())
                },
            )
            .unwrap();
    }

    /// The title each counted play is bound to, by what was scrobbled.
    fn bound(&self) -> Vec<String> {
        let sql = "SELECT json_extract(o.record, '$.title') || ' -> '
                          || coalesce(ta.display_title, '-')
                   FROM play_event pe
                   JOIN play_event_observation peo ON peo.play_event_id = pe.id AND peo.role = 'primary'
                   JOIN history_observation o ON o.id = peo.observation_id
                   LEFT JOIN track ta ON ta.id = pe.track_id
                   WHERE o.kind IN ('scrobble_import', 'stream_import')
                   ORDER BY json_extract(o.record, '$.title')";
        self.library
            .read(move |connection| {
                let mut statement = connection.prepare(sql)?;
                let rows = statement.query_map([], |row| row.get(0))?;
                Ok(rows.collect::<Result<Vec<String>, _>>()?)
            })
            .unwrap()
    }
}

#[test]
fn a_bound_track_is_judged_again_at_each_sync() {
    let rig = rig();
    let mut acoustic = record(T0 - 2 * HOUR, "Moss Arcade", "Paper Kites", 0);
    acoustic.track.album = Some("Acoustic Sessions".to_owned());
    rig.ingest(&batch(
        vec![acoustic, record(T0 - HOUR, "Moss Arcade", "Salt Road", 0)],
        T0 - 4 * HOUR,
        T0,
    ));
    // The album fits none of the one recording's appearances: held back.
    assert_eq!(rig.bound(), ["Paper Kites -> -", "Salt Road -> Salt Road"]);
    let report = rig
        .library
        .history()
        .import_report(rig.account, 10)
        .unwrap();
    assert_eq!(report.doubtful[0].doubt, "album");

    // Bound as matcher 1 bound them: the acoustic play to the album track,
    // and Salt Road to the wrong song.
    rig.force(
        ("Moss Arcade", "Acoustic Sessions", "Paper Kites"),
        "Paper Kites",
        "resolver",
    );
    rig.force(
        ("Moss Arcade", "Tin Weather", "Salt Road"),
        "Lanternfish",
        "resolver",
    );
    assert_eq!(
        rig.bound(),
        ["Paper Kites -> Paper Kites", "Salt Road -> Lanternfish"]
    );
    // Judged again, the one is released and the other moved.
    let told = crate::testing::told(&rig.library);
    assert_eq!(
        rig.library
            .history()
            .match_library_for(rig.account)
            .unwrap(),
        2
    );
    let stats = vec![ritornel_contract::LibraryChange::Stats];
    assert_eq!(told.since(), [("identity.matchScrobbles", stats)]);
    assert_eq!(rig.bound(), ["Paper Kites -> -", "Salt Road -> Salt Road"]);
    assert_eq!(
        rig.one(
            "SELECT count(*) FROM source_item WHERE item_kind = 'scrobble_subject'
                 AND current_recording_id IS NULL"
        ),
        "1"
    );
    // A second judgement changes nothing and writes nothing.
    let before = rig.revision();
    assert_eq!(
        rig.library
            .history()
            .match_library_for(rig.account)
            .unwrap(),
        0
    );
    assert_eq!(rig.revision(), before);

    // The owner's own binding is never judged again.
    rig.force(
        ("Moss Arcade", "Acoustic Sessions", "Paper Kites"),
        "Paper Kites",
        "person",
    );
    assert_eq!(
        rig.library
            .history()
            .match_library_for(rig.account)
            .unwrap(),
        0
    );
    assert_eq!(
        rig.bound(),
        ["Paper Kites -> Paper Kites", "Salt Road -> Salt Road"]
    );
}

#[test]
fn a_recording_the_owner_excluded_is_never_bound_even_through_a_merge() {
    let rig = rig();
    rig.ingest(&batch(
        vec![record(T0 - HOUR, "Moss Arcade", "Paper Kites", 0)],
        T0 - 2 * HOUR,
        T0,
    ));
    assert_eq!(rig.bound(), ["Paper Kites -> Paper Kites"]);
    // The owner said the track is not a recording that has since been
    // merged into the one it is bound to.
    let key = provider_key("Moss Arcade", Some("Tin Weather"), "Paper Kites");
    rig.library
        .write(
            WriteRequest {
                method: "test.exclude",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let connection = write.connection();
                let kept: i64 = connection.query_row(
                    "SELECT recording_id FROM track WHERE display_title = 'Paper Kites'",
                    [],
                    |row| row.get(0),
                )?;
                let pid = write.new_id()?;
                connection.execute(
                    "INSERT INTO entity (id, kind, public_uuid, rev)
                     VALUES (900, 'recording', ?1, ?2)",
                    (pid.as_bytes(), write.rev()),
                )?;
                connection.execute(
                    "INSERT INTO recording (id, public_uuid, display_title, rev)
                     VALUES (900, ?1, 'Paper Kites', ?2)",
                    (pid.as_bytes(), write.rev()),
                )?;
                connection.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (900, 'recording', ?1, ?2)",
                    (kept, write.rev()),
                )?;
                connection.execute(
                    "INSERT INTO curation_decision
                       (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                     SELECT ?4, 'exclude', 'actor', 'person',
                            json_object('sourceItemId', id, 'recordingId', 900), ?2, ?3
                     FROM source_item WHERE provider_key = ?1",
                    (
                        &key,
                        write.now_ms(),
                        write.rev(),
                        write.new_id()?.as_bytes(),
                    ),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    assert_eq!(
        rig.library
            .history()
            .match_library_for(rig.account)
            .unwrap(),
        1
    );
    assert_eq!(rig.bound(), ["Paper Kites -> -"]);
    // The report counts it, as absent: the library has nothing else it
    // could be.
    let report = rig
        .library
        .history()
        .import_report(rig.account, 10)
        .unwrap();
    assert_eq!((report.matched_tracks, report.absent_tracks), (0, 1));
    // And judged again, nothing is written.
    let before = rig.revision();
    assert_eq!(
        rig.library
            .history()
            .match_library_for(rig.account)
            .unwrap(),
        0
    );
    assert_eq!(rig.revision(), before);
}

impl Rig {
    /// Judges every subject again in the write itself, past the read that
    /// picks which differ, and says how many bindings changed.
    fn rematch(&self) -> String {
        let account = self.account;
        self.library
            .write(
                WriteRequest {
                    method: "test.match",
                    command: None,
                    client: None,
                }
                .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
                move |write| Ok(match_account_in_write(write, account)?.to_string()),
            )
            .unwrap()
            .result_json
    }

    /// Runs `sql` in a write, with `?1` the revision.
    pub(crate) fn exec(&self, sql: &'static str) {
        self.library
            .write(
                WriteRequest {
                    method: "test.exec",
                    command: None,
                    client: None,
                }
                .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
                move |write| {
                    let connection = write.connection();
                    let mut rest = sql;
                    while let Some(end) = rest.find(';') {
                        let (one, after) = rest.split_at(end);
                        rest = &after[1..];
                        if !one.trim().is_empty() {
                            let mut stmt = connection.prepare(one)?;
                            if stmt.parameter_count() == 0 {
                                stmt.execute([])?;
                            } else {
                                stmt.execute([write.rev()])?;
                            }
                        }
                    }
                    Ok(String::new())
                },
            )
            .unwrap();
    }
}

#[test]
fn a_binding_through_a_merge_is_kept_so_that_undoing_the_merge_is_exact() {
    let rig = rig();
    let mut plain = record(T0 - HOUR, "Moss Arcade", "Paper Kites", 0);
    plain.track.album = None;
    rig.ingest(&batch(vec![plain], T0 - 2 * HOUR, T0));
    let orig_rec: i64 = rig
        .one("SELECT recording_id FROM track WHERE display_title = 'Paper Kites'")
        .parse()
        .unwrap();
    let orig_app: i64 = rig
        .one("SELECT id FROM track WHERE display_title = 'Paper Kites'")
        .parse()
        .unwrap();
    // A second file of the song, once a recording of its own and since
    // merged into the first: the song is on two appearances, so a play
    // with no album binds to the recording and to neither.
    rig.exec(
        "INSERT INTO entity (id, kind, public_uuid, rev)
           VALUES (900, 'recording', X'09000900090009000900090009000900', ?1);
         INSERT INTO recording (id, public_uuid, display_title, rev)
           VALUES (900, X'09000900090009000900090009000900', 'Paper Kites', ?1);
         INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
           SELECT 900, 'recording', recording_id, ?1
           FROM track WHERE display_title = 'Paper Kites';
         INSERT INTO entity (id, kind, public_uuid, rev)
           VALUES (901, 'track', X'09010901090109010901090109010901', ?1);
         INSERT INTO track
           (id, public_uuid, recording_id, release_id, display_title, rev)
           SELECT 901, X'09010901090109010901090109010901', 900, release_id, 'Paper Kites', ?1
           FROM track WHERE display_title = 'Paper Kites' AND id <> 901;
         INSERT INTO source_item
           (id, public_uuid, source_id, item_kind, provider_key, size_bytes, mtime_ms,
            first_seen_at_ms, rev)
           SELECT 900, randomblob(16), source_id, 'file', 'Moss Arcade/copy.flac', 1, 0, 0, ?1
           FROM source_item WHERE item_kind = 'file' LIMIT 1;
         INSERT INTO placement
           (source_item_id, recording_id, track_id, release_id, release_group_id, method, rev)
           SELECT 900, 900, 901, r.id, r.release_group_id, 'new', ?1
           FROM track t JOIN release r ON r.id = t.release_id WHERE t.id = 901;",
    );
    // The play was bound to the merged recording before the merge.
    rig.exec(
        "UPDATE placement SET recording_id = 900, track_id = NULL, release_id = NULL,
                release_group_id = NULL
           WHERE source_item_id IN
             (SELECT id FROM source_item WHERE item_kind = 'scrobble_subject');",
    );
    let bound = "SELECT a.recording_id || ' ' || coalesce(a.track_id, '-') FROM placement a
                 JOIN source_item si ON si.id = a.source_item_id
                 WHERE si.item_kind = 'scrobble_subject'";
    assert_eq!(rig.one(bound), "900 -");
    // Judged again, it is where the merge sends it: nothing is written, and
    // the binding still names the recording a merge's undo gives back.
    let before = rig.revision();
    assert_eq!(
        rig.library
            .history()
            .match_library_for(rig.account)
            .unwrap(),
        0
    );
    assert_eq!(rig.revision(), before);
    assert_eq!(rig.one(bound), "900 -");
    // The write, given it, agrees, and says nothing changed shown: as a
    // second matcher past the same read would.
    let told = crate::testing::told(&rig.library);
    assert_eq!(rig.rematch(), "0");
    assert_eq!(told.since(), [("test.match", vec![])]);
    assert_eq!(rig.one(bound), "900 -");

    // So too a binding to an appearance merged into another.
    rig.exec(
        "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
           SELECT 901, 'track', id, ?1 FROM track
           WHERE display_title = 'Paper Kites' AND id <> 901;
         UPDATE placement SET recording_id = 900, track_id = 901,
                release_id = (SELECT release_id FROM track WHERE id = 901),
                release_group_id = (
                  SELECT r.release_group_id FROM track t JOIN release r ON r.id = t.release_id
                  WHERE t.id = 901
                )
           WHERE source_item_id IN
             (SELECT id FROM source_item WHERE item_kind = 'scrobble_subject');",
    );
    assert_eq!(
        rig.one("SELECT id FROM track WHERE display_title = 'Paper Kites' AND id <> 901"),
        orig_app.to_string()
    );
    let before = rig.revision();
    assert_eq!(
        rig.library
            .history()
            .match_library_for(rig.account)
            .unwrap(),
        0
    );
    assert_eq!(rig.revision(), before);
    assert_eq!(rig.one(bound), "900 901");
    assert_eq!(rig.rematch(), "0");
    assert_eq!(rig.one(bound), "900 901");

    // But an appearance merged into one of another recording carries the
    // play to a recording it was never counted for: it is bound again.
    rig.exec(
        "INSERT INTO entity (id, kind, public_uuid, rev)
           VALUES (950, 'recording', X'09500950095009500950095009500950', ?1);
         INSERT INTO recording (id, public_uuid, display_title, rev)
           VALUES (950, X'09500950095009500950095009500950', 'Paper Kites', ?1);
         INSERT INTO entity (id, kind, public_uuid, rev)
           VALUES (951, 'track', X'09510951095109510951095109510951', ?1);
         INSERT INTO track
           (id, public_uuid, recording_id, release_id, display_title, rev)
           SELECT 951, X'09510951095109510951095109510951', 950, release_id, 'Paper Kites', ?1
           FROM track WHERE display_title = 'Paper Kites' AND id NOT IN (901, 951);
         INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
           SELECT 951, 'track', id, ?1 FROM track
           WHERE display_title = 'Paper Kites' AND id NOT IN (901, 951);
         UPDATE placement SET recording_id = 950, track_id = 951,
                release_id = (SELECT release_id FROM track WHERE id = 951),
                release_group_id = (
                  SELECT r.release_group_id FROM track t JOIN release r ON r.id = t.release_id
                  WHERE t.id = 951
                )
           WHERE source_item_id IN
             (SELECT id FROM source_item WHERE item_kind = 'scrobble_subject');",
    );
    assert_eq!(
        rig.library
            .history()
            .match_library_for(rig.account)
            .unwrap(),
        1
    );
    assert_eq!(rig.one(bound), format!("{orig_rec} {orig_app}"));
    // And its play counts for the recording it is bound to now.
    assert_eq!(rig.one(PLAYED), format!("{orig_rec} {orig_app}"));
}

/// The recording and song the play counts for.
const PLAYED: &str = "SELECT recording_id || ' ' || coalesce(track_id, '-') FROM play_event";

#[test]
fn a_song_whose_own_recording_was_merged_keeps_its_binding() {
    let rig = rig();
    let orig_rec: i64 = rig
        .one("SELECT recording_id FROM track WHERE display_title = 'Paper Kites'")
        .parse()
        .unwrap();
    // The song is also on another record, as a recording once of its own
    // and merged into the first by way of a third.
    rig.exec(
        "INSERT INTO entity (id, kind, public_uuid, rev)
           VALUES (971, 'recording', X'09710971097109710971097109710971', ?1);
         INSERT INTO recording (id, public_uuid, display_title, rev)
           VALUES (971, X'09710971097109710971097109710971', 'Paper Kites', ?1);
         INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
           SELECT 971, 'recording', recording_id, ?1
           FROM track WHERE display_title = 'Paper Kites';
         INSERT INTO entity (id, kind, public_uuid, rev)
           VALUES (970, 'recording', X'09700970097009700970097009700970', ?1);
         INSERT INTO recording (id, public_uuid, display_title, rev)
           VALUES (970, X'09700970097009700970097009700970', 'Paper Kites', ?1);
         INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
           SELECT 970, 'recording', recording_id, ?1
           FROM track WHERE display_title = 'Paper Kites';
         INSERT INTO entity (id, kind, public_uuid, rev)
           VALUES (972, 'release', X'09720972097209720972097209720972', ?1);
         INSERT INTO release (id, public_uuid, release_group_id, display_title, rev)
           SELECT 972, X'09720972097209720972097209720972', release_group_id, 'Night Drives', ?1
           FROM release
           WHERE id = (SELECT release_id FROM track WHERE display_title = 'Paper Kites');
         INSERT INTO entity (id, kind, public_uuid, rev)
           VALUES (973, 'track', X'09730973097309730973097309730973', ?1);
         INSERT INTO track
           (id, public_uuid, recording_id, release_id, display_title, rev)
           VALUES (973, X'09730973097309730973097309730973', 970, 972, 'Paper Kites', ?1);
         INSERT INTO source_item
           (id, public_uuid, source_id, item_kind, provider_key, size_bytes, mtime_ms,
            first_seen_at_ms, rev)
           SELECT 970, randomblob(16), source_id, 'file', 'Night Drives/07.flac', 1, 0, 0, ?1
           FROM source_item WHERE item_kind = 'file' LIMIT 1;
         INSERT INTO placement (source_item_id, recording_id, track_id, method, rev)
           VALUES (970, 970, 973, 'new', ?1);",
    );
    let mut there = record(T0 - HOUR, "Moss Arcade", "Paper Kites", 0);
    there.track.album = Some("Night Drives".to_owned());
    rig.ingest(&batch(vec![there], T0 - 2 * HOUR, T0));
    // Bound to that song, whose own recording is the one it was.
    let bound = "SELECT a.recording_id || ' ' || coalesce(a.track_id, '-') FROM placement a
                 JOIN source_item si ON si.id = a.source_item_id
                 WHERE si.item_kind = 'scrobble_subject'";
    assert_eq!(rig.one(bound), "970 973");
    assert_eq!(rig.one(PLAYED), format!("{orig_rec} 973"));
    // Judged again, by both passes, it is kept as it is.
    let before = rig.revision();
    assert_eq!(
        rig.library
            .history()
            .match_library_for(rig.account)
            .unwrap(),
        0
    );
    assert_eq!(rig.revision(), before);
    assert_eq!(rig.rematch(), "0");
    assert_eq!(rig.one(bound), "970 973");
}

#[test]
fn a_play_bound_to_a_song_no_file_reaches_is_bound_again() {
    let rig = rig();
    let orig_rec: i64 = rig
        .one("SELECT recording_id FROM track WHERE display_title = 'Paper Kites'")
        .parse()
        .unwrap();
    let orig_app: i64 = rig
        .one("SELECT id FROM track WHERE display_title = 'Paper Kites'")
        .parse()
        .unwrap();
    rig.ingest(&batch(
        vec![record(T0 - HOUR, "Moss Arcade", "Paper Kites", 0)],
        T0 - 2 * HOUR,
        T0,
    ));
    let bound = "SELECT a.recording_id || ' ' || coalesce(a.track_id, '-') FROM placement a
                 JOIN source_item si ON si.id = a.source_item_id
                 WHERE si.item_kind = 'scrobble_subject'";
    assert_eq!(rig.one(bound), format!("{orig_rec} {orig_app}"));
    // The song's file is retagged onto another copy of the record, as a
    // rescan would bind it: the song it left keeps its row, and no file
    // reaches it.
    rig.exec(
        "INSERT INTO entity (id, kind, public_uuid, rev)
           VALUES (960, 'release', X'09600960096009600960096009600960', ?1);
         INSERT INTO release (id, public_uuid, release_group_id, display_title, rev)
           SELECT 960, X'09600960096009600960096009600960', release_group_id, 'Tin Weather', ?1
           FROM release
           WHERE id = (SELECT release_id FROM track WHERE display_title = 'Paper Kites');
         INSERT INTO entity (id, kind, public_uuid, rev)
           VALUES (961, 'track', X'09610961096109610961096109610961', ?1);
         INSERT INTO track
           (id, public_uuid, recording_id, release_id, display_title, rev)
           SELECT 961, X'09610961096109610961096109610961', recording_id, 960, 'Paper Kites', ?1
           FROM track WHERE display_title = 'Paper Kites';
         UPDATE placement SET track_id = 961, method = 'tags_duration'
           WHERE track_id = (
             SELECT id FROM track WHERE display_title = 'Paper Kites' AND id <> 961
           ) AND source_item_id IN (SELECT id FROM source_item WHERE item_kind = 'file');",
    );
    // At the next judgement the play follows the song to the copy a file
    // reaches, and stays on its recording.
    assert_eq!(rig.one(PLAYED), format!("{orig_rec} {orig_app}"));
    assert_eq!(
        rig.library
            .history()
            .match_library_for(rig.account)
            .unwrap(),
        1
    );
    assert_eq!(rig.one(bound), format!("{orig_rec} 961"));
    assert_eq!(rig.one(PLAYED), format!("{orig_rec} 961"));
    assert_eq!(
        rig.library
            .history()
            .match_library_for(rig.account)
            .unwrap(),
        0
    );
}

#[test]
fn the_matcher_never_writes_over_the_owners_binding() {
    let rig = rig();
    let mut acoustic = record(T0 - HOUR, "Moss Arcade", "Paper Kites", 0);
    acoustic.track.album = Some("Acoustic Sessions".to_owned());
    rig.ingest(&batch(vec![acoustic], T0 - 2 * HOUR, T0));
    // The owner binds it between the matcher's reading and its writing:
    // the write judges only what is not the owner's.
    rig.force(
        ("Moss Arcade", "Acoustic Sessions", "Paper Kites"),
        "Lanternfish",
        "person",
    );
    let item = (
        rig.one("SELECT id FROM source_item WHERE item_kind = 'scrobble_subject'")
            .parse()
            .unwrap(),
        "Moss Arcade".to_owned(),
        Some("Acoustic Sessions".to_owned()),
        "Paper Kites".to_owned(),
    );
    let changed = rig
        .library
        .write(
            WriteRequest {
                method: "test.match",
                command: None,
                client: None,
            }
            .scoped(
                WriteScope::NonCatalog,
                InvalidationSet::STATS | InvalidationSet::RATINGS,
            ),
            move |write| Ok(match_subjects_in_write(write, &[item])?.to_string()),
        )
        .unwrap();
    assert_eq!(changed.result_json, "0");
    assert_eq!(rig.bound(), ["Paper Kites -> Lanternfish"]);
    assert_eq!(
        rig.one(
            "SELECT count(*) FROM placement p JOIN source_item si ON si.id = p.source_item_id
             WHERE si.item_kind = 'scrobble_subject'"
        ),
        "1"
    );
}

#[test]
fn unmatched_scrobble_loses_placement() {
    let rig = rig();
    rig.ingest(&batch(
        vec![record(T0 - HOUR, "Moss Arcade", "Paper Kites", 0)],
        T0 - 2 * HOUR,
        T0,
    ));
    assert_eq!(rig.bound(), ["Paper Kites -> Paper Kites"]);
    assert_eq!(
        rig.one(
            "SELECT count(*) FROM placement p JOIN source_item si ON si.id = p.source_item_id
             WHERE si.item_kind = 'scrobble_subject'"
        ),
        "1"
    );

    // Add a second distinct recording with the same artist and title so the
    // scrobble text becomes doubtful and its binding is released.
    rig.exec(
        "INSERT INTO entity (id, kind, public_uuid, rev)
           VALUES (990, 'recording', X'09900990099009900990099009900990', ?1);
         INSERT INTO recording
           (id, public_uuid, display_title, display_artist_credit_id, rev)
         SELECT 990, X'09900990099009900990099009900990', display_title,
                display_artist_credit_id, ?1
         FROM recording WHERE display_title = 'Paper Kites' AND id <> 990;
         INSERT INTO entity (id, kind, public_uuid, rev)
           VALUES (991, 'track', X'09910991099109910991099109910991', ?1);
         INSERT INTO track
           (id, public_uuid, recording_id, release_id, display_title,
            display_artist_credit_id, rev)
         SELECT 991, X'09910991099109910991099109910991', 990, release_id, display_title,
                display_artist_credit_id, ?1
         FROM track WHERE display_title = 'Paper Kites' AND id <> 991;
         INSERT INTO source_item
           (id, public_uuid, source_id, provider_key, item_kind, current_recording_id,
            first_seen_at_ms, rev)
         SELECT 990, randomblob(16), source_id, 'extra/paper-kites-2.flac', 'file', 990, 1, ?1
         FROM source_item WHERE item_kind = 'file' LIMIT 1;
         INSERT INTO placement (source_item_id, recording_id, track_id, method, rev)
           VALUES (990, 990, 991, 'tags_duration', ?1);",
    );

    assert_eq!(
        rig.library
            .history()
            .match_library_for(rig.account)
            .unwrap(),
        1
    );
    assert_eq!(rig.bound(), ["Paper Kites -> -"]);
    assert_eq!(rig.one(PLAYED), "-");

    // Re-running the matcher writes nothing more.
    assert_eq!(
        rig.library
            .history()
            .match_library_for(rig.account)
            .unwrap(),
        0
    );
    assert_eq!(
        rig.one(
            "SELECT count(*) FROM placement p JOIN source_item si ON si.id = p.source_item_id
             WHERE si.item_kind = 'scrobble_subject'"
        ),
        "0"
    );

    // Also test an `absent` verdict unbind (recording excluded -> doubt is null, candidates is 0).
    let rig2 = self::rig();
    rig2.ingest(&batch(
        vec![record(T0 - HOUR, "Moss Arcade", "Paper Kites", 0)],
        T0 - 2 * HOUR,
        T0,
    ));
    assert_eq!(rig2.bound(), ["Paper Kites -> Paper Kites"]);
    rig2.exec(
        "INSERT INTO curation_decision
           (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
         SELECT randomblob(16), 'exclude', 'actor', 'person',
                json_object(
                  'sourceItemId', si.id,
                  'recordingId', (
                    SELECT recording_id FROM track WHERE display_title = 'Paper Kites'
                  )
                ), 1, ?1
         FROM source_item si WHERE si.item_kind = 'scrobble_subject';",
    );
    assert_eq!(
        rig2.library
            .history()
            .match_library_for(rig2.account)
            .unwrap(),
        1
    );
    assert_eq!(rig2.bound(), ["Paper Kites -> -"]);
    assert_eq!(rig2.one(PLAYED), "-");
    assert_eq!(
        rig2.one(
            "SELECT count(*) FROM placement p JOIN source_item si ON si.id = p.source_item_id
             WHERE si.item_kind = 'scrobble_subject'"
        ),
        "0"
    );
}

/// An invented stream of `title` on the invented album, which started at
/// `start_ms` and played `played_ms`.
pub(crate) fn stream(
    start_ms: i64,
    played_ms: i64,
    title: &str,
) -> ritornel_contract::SpotifyStream {
    ritornel_contract::SpotifyStream {
        ended_at_ms: start_ms + played_ms,
        played_ms,
        track_uri: format!("spotify:track:{}", title.replace(' ', "")),
        title: title.to_owned(),
        artist: "Moss Arcade".to_owned(),
        album: Some("Tin Weather".to_owned()),
        reason_start: Some("trackdone".to_owned()),
        reason_end: Some("trackdone".to_owned()),
        shuffle: Some(false),
        skipped: Some(false),
        offline: Some(false),
        offline_timestamp: None,
        incognito: Some(false),
        platform: Some(ritornel_contract::Platform::Mac),
        hardware_kind: Some(ritornel_contract::HardwareKind::Computer),
        via: Some(ritornel_contract::PlayedVia::App),
    }
}

#[test]
fn a_dry_run_offers_no_stream_a_scrobble_set_aside_and_writes_nothing() {
    let rig = rig();
    // An earlier read whose pages shifted stored Paper Kites twice in its
    // second, and Lanternfish not at all; a full read sets the second
    // Paper Kites aside.
    let shifted = batch(
        vec![
            record(T0 - 3 * HOUR, "Moss Arcade", "Paper Kites", 0),
            record(T0 - 3 * HOUR, "Moss Arcade", "Paper Kites", 1),
        ],
        T0 - 4 * HOUR,
        T0,
    );
    rig.ingest(&shifted);
    let held = batch(
        vec![
            record(T0 - 3 * HOUR, "Moss Arcade", "Paper Kites", 0),
            record(T0 - 3 * HOUR, "Moss Arcade", "Lanternfish", 0),
        ],
        T0 - 4 * HOUR,
        T0,
    );
    assert_eq!(rig.read(&held, true).set_aside, 1);
    let revision = rig.revision();

    // Two streams of it start within seconds of both scrobbles: offered,
    // the one set aside would join the second.
    let streams = vec![
        stream(T0 - 3 * HOUR + 2000, 200_000, "Paper Kites"),
        stream(T0 - 3 * HOUR - 5000, 210_000, "Paper Kites"),
    ];
    let report = rig.library.history().stream_dry_run(streams).unwrap();
    assert_eq!(rig.revision(), revision, "a dry run writes nothing");
    assert_eq!(
        (
            report.scrobbles,
            report.scrobbles_excluded,
            report.scrobbles_echoes
        ),
        (2, 1, 0)
    );
    assert_eq!(report.events, 2);
    let start = &report.tiers[0];
    assert_eq!(
        (&start.tier, start.joined),
        (&ritornel_contract::StreamTier::Start, 1)
    );
    let year = report.years.iter().find(|year| year.streams > 0).unwrap();
    // Lanternfish has no stream and stays a scrobble alone.
    assert_eq!((year.joined_start, year.scrobbles_alone), (1, 1));
    // The other stream is alone: its track ran to its end, so its length
    // is known, and all of it was played.
    assert_eq!(year.alone_counted, 1);
    assert_eq!(year.plays_after, year.plays_before + 1);
    assert_eq!(year.counted_after, year.counted_before + 1);
}

#[test]
fn a_streams_track_binds_as_a_scrobble_of_its_names_does_and_is_held_back_off_its_album() {
    let rig = rig();
    let scrobbled = batch(
        vec![record(T0 - 3 * HOUR, "Moss Arcade", "Paper Kites", 0)],
        T0 - 4 * HOUR,
        T0,
    );
    rig.ingest(&scrobbled);
    let mut elsewhere = stream(T0 - 2 * HOUR, 200_000, "Lanternfish");
    elsewhere.album = Some("A Record It Is Not On".to_owned());
    apply(
        &rig,
        1,
        vec![
            stream(T0 - 3 * HOUR + 2000, 200_000, "Paper Kites"),
            elsewhere,
        ],
    );
    let plays = derived_history(&rig.library.history()).unwrap();
    // Applying judged the run's tracks in its own write.
    assert_eq!(rig.library.history().match_library().unwrap(), 0);
    // The stream's Paper Kites is bound where the scrobble of the same
    // names is.
    let recording_of = |kind: &str, title: &str| {
        rig.one(&format!(
            "SELECT coalesce(si.current_recording_id, 0) FROM source_item si
             JOIN history_observation o ON o.source_item_id = si.id
             WHERE si.item_kind = '{kind}' AND json_extract(o.record, '$.title') = '{title}'
             LIMIT 1"
        ))
    };
    assert_ne!(recording_of("spotify_track", "Paper Kites"), "0");
    assert_eq!(
        recording_of("spotify_track", "Paper Kites"),
        recording_of("scrobble_subject", "Paper Kites")
    );
    // Lanternfish is on the invented album, and the stream says another:
    // it is held back.
    assert_eq!(recording_of("spotify_track", "Lanternfish"), "0");
    // The play the stream speaks for, the scrobble joined to it, names the
    // song.
    assert_eq!(
        rig.one(
            "SELECT coalesce(pe.recording_id, 0) FROM play_event pe
             JOIN play_event_observation peo ON peo.play_event_id = pe.id
             WHERE peo.joined_by = 'start'"
        ),
        recording_of("scrobble_subject", "Paper Kites")
    );
    assert_eq!(derived_history(&rig.library.history()).unwrap(), plays);
    // Judged again with nothing changed, nothing is written.
    let revision = rig.revision();
    assert_eq!(rig.library.history().match_library().unwrap(), 0);
    assert_eq!(rig.revision(), revision);
}

/// The streams in force: those that a run whose newest ledger entry is
/// `applied` held.
fn in_force(rig: &Rig) -> String {
    rig.one(
        "SELECT count(DISTINCT h.observation_id) FROM import_run_stream h
         JOIN import_run r ON r.id = h.run_id
         WHERE r.state = 'applied'",
    )
}

fn apply(rig: &Rig, run: u8, streams: Vec<ritornel_contract::SpotifyStream>) -> crate::StoredRun {
    rig.library
        .history()
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            Id::from_bytes([run; 16]),
            streams,
            "ritornelctl 0.1.0".to_owned(),
        )
        .unwrap()
        .0
}

fn undo(rig: &Rig, run: u8) -> crate::StoredRun {
    rig.library
        .history()
        .undo_streams(
            WriteRequest {
                method: crate::UNDO_METHOD,
                command: None,
                client: None,
            },
            Id::from_bytes([run; 16]),
        )
        .unwrap()
}

#[test]
fn an_apply_reports_what_it_did_as_the_dry_run_would_and_a_second_reports_nothing() {
    let rig = rig();
    rig.ingest(&first_batch());
    let archive = vec![
        stream(T0 - 3 * HOUR + 2000, 200_000, "Paper Kites"),
        stream(T0 - 2 * HOUR, 180_000, "Lanternfish"),
    ];
    let mut before = rig
        .library
        .history()
        .stream_dry_run(archive.clone())
        .unwrap();
    let request = || WriteRequest {
        method: crate::APPLY_METHOD,
        command: None,
        client: None,
    };
    let run = Id::from_bytes([1; 16]);
    let (_, report) = rig
        .library
        .history()
        .apply_streams(
            request(),
            run,
            archive.clone(),
            "ritornelctl 0.1.0".to_owned(),
        )
        .unwrap();
    let mut report = report.expect("an apply that writes reports what it did");
    // Worked out as the dry run is, from the library as the write saw it,
    // which nothing changed in between.
    (before.made_at_ms, report.made_at_ms) = (0, 0);
    assert_eq!(report, before);
    let (_, again) = rig
        .library
        .history()
        .apply_streams(request(), run, archive, "ritornelctl 0.1.0".to_owned())
        .unwrap();
    assert!(again.is_none(), "a run applied before reports nothing");
}

#[test]
fn a_run_is_stored_once_in_one_write_and_undone_by_a_row_of_its_ledger() {
    let rig = rig();
    rig.ingest(&first_batch());
    let plays = derived_history(&rig.library.history()).unwrap();
    let archive = vec![
        stream(T0 - 3 * HOUR + 2000, 200_000, "Paper Kites"),
        stream(T0 - 2 * HOUR, 180_000, "Lanternfish"),
        stream(T0 - 2 * HOUR, 180_000, "Lanternfish"),
    ];
    let observations = "SELECT count(*) FROM history_observation WHERE kind = 'stream_import'";

    // One revision stores the three and derives every play again: the
    // scrobbles of Paper Kites and Lanternfish join their streams, which
    // speak for their plays.
    let revision = rig.revision();
    let first = apply(&rig, 1, archive.clone());
    assert_eq!(rig.revision(), revision + 1);
    assert_eq!(
        (first.streams, first.new_streams, first.in_force),
        (3, 3, true)
    );
    assert_eq!(rig.one(observations), "3");
    assert_ne!(derived_history(&rig.library.history()).unwrap(), plays);
    assert_eq!(
        rig.one("SELECT count(*) FROM play_event_observation WHERE joined_by = 'start'"),
        "2"
    );
    let rebuilt = rig
        .library
        .history()
        .rebuild_history(
            WriteRequest {
                method: "history.rebuild",
                command: None,
                client: None,
            },
            true,
            |rebuilt| rebuilt.changed.to_string(),
        )
        .unwrap();
    assert_eq!(rebuilt, "0", "a rebuild finds what applying derived");

    // The same run again writes nothing; the same archive in a new run
    // stores no stream, and records the run.
    assert_eq!(apply(&rig, 1, archive.clone()), first);
    assert_eq!(rig.revision(), revision + 1);
    let again = apply(&rig, 2, archive.clone());
    assert_eq!((again.streams, again.new_streams), (3, 0));
    assert_eq!(rig.one(observations), "3");
    // A later archive stores only what this one lacked: a new track, and
    // a third report of Lanternfish that sorts before the two stored.
    let mut later = archive.clone();
    later.push(stream(T0 - HOUR, 200_000, "Salt Road"));
    let mut third_report = stream(T0 - 2 * HOUR, 180_000, "Lanternfish");
    third_report.reason_end = Some("endplay".to_owned());
    later.insert(0, third_report);
    let third = apply(&rig, 3, later);
    assert_eq!((third.streams, third.new_streams), (5, 2));
    assert_eq!(rig.one(observations), "5");
    assert_eq!(in_force(&rig), "5");

    // Undoing the first of the runs leaves in force what the others held.
    let revision = rig.revision();
    let undone = undo(&rig, 1);
    assert!(!undone.in_force);
    assert_eq!(rig.revision(), revision + 1);
    assert_eq!(in_force(&rig), "5");
    // Undone again, nothing is written.
    assert_eq!(undo(&rig, 1), undone);
    assert_eq!(rig.revision(), revision + 1);
    undo(&rig, 2);
    undo(&rig, 3);
    assert_eq!(in_force(&rig), "0");
    assert_eq!(rig.one(observations), "5", "nothing is removed");
    // With every run undone, every play is as it was, IDs included.
    assert_eq!(derived_history(&rig.library.history()).unwrap(), plays);
    assert_eq!(
        rig.library
            .history()
            .stored_runs()
            .unwrap()
            .iter()
            .map(|run| run.run)
            .collect::<Vec<_>>(),
        [3, 2, 1].map(|run| Id::from_bytes([run; 16]))
    );

    // The export carries each stream's own fields, the runs with when each
    // was applied and undone, and what each held.
    let scratch = crate::testing::Scratch::new();
    let exported = rig
        .library
        .history()
        .export_record(scratch.path(), T0)
        .unwrap();
    assert_eq!((exported.runs, exported.run_streams), (3, 11));
    let observations = std::fs::read_to_string(scratch.path().join("observations.jsonl")).unwrap();
    let streams: Vec<serde_json::Value> = observations
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|line| line["streamImport"]["stream"].is_object())
        .collect();
    assert_eq!(streams.len(), 5);
    assert_eq!(streams[0]["streamImport"]["stream"]["platform"], "mac");
    assert_eq!(
        streams[0]["streamImport"]["stream"]["hardwareKind"],
        "computer"
    );
    let runs = std::fs::read_to_string(scratch.path().join("runs.jsonl")).unwrap();
    let first_run: serde_json::Value = serde_json::from_str(runs.lines().next().unwrap()).unwrap();
    assert!(first_run["appliedAtMs"].is_i64(), "{first_run}");
    assert!(first_run["undoneAtMs"].is_i64(), "{first_run}");
    let run_streams = std::fs::read_to_string(scratch.path().join("run_streams.jsonl")).unwrap();
    assert_eq!(
        streams[0],
        serde_json::json!({
            "capturedAtMs": 1_794_765_802_000_i64,
            "endpointId": "endpoint_01a1e10280807adb9cdddedfe0e1e2e3",
            "externalKey": concat!(
                "7370313a313739343736353830323030303a",
                "3230303030303a50617065724b697465733a30"
            ),
            "item": {
                "itemKind": "spotify_track",
                "providerKey": "spotify:track:PaperKites",
                "sourceId": "source_01a1e102808074e5a6e7e8e9eaebeced",
                "sourceItemId": "sourceitem_01a1e10280807eefb0f1f2f3f4f5f6f7",
            },
            "kind": "stream_import",
            "listenerId": "listener_01a1e10280807e5fa061626364656667",
            "receivedAtMs": 1_794_776_400_000_i64,
            "record": {
                "album": "Tin Weather",
                "artist": "Moss Arcade",
                "endedAtMs": 1_794_765_802_000_i64,
                "incognito": false,
                "offline": false,
                "playedMs": 200_000,
                "reasonEnd": "trackdone",
                "reasonStart": "trackdone",
                "shuffle": false,
                "skipped": false,
                "title": "Paper Kites",
                "trackUri": "spotify:track:PaperKites",
            },
            "recordVersion": 1,
            "streamImport": {
                "album": "Tin Weather",
                "artist": "Moss Arcade",
                "playedAtMs": 1_794_765_602_000_i64,
                "stream": {
                    "endedAtMs": 1_794_765_802_000_i64,
                    "hardwareKind": "computer",
                    "incognito": false,
                    "offline": false,
                    "platform": "mac",
                    "playedMs": 200_000,
                    "reasonEnd": "trackdone",
                    "reasonStart": "trackdone",
                    "shuffle": false,
                    "skipped": false,
                    "via": "app",
                },
                "title": "Paper Kites",
            },
            "zoneBasis": "none",
        })
    );
    assert_eq!(
        first_run,
        serde_json::json!({
            "appliedAtMs": 1_794_776_400_000_i64,
            "appliedByServerId": "server_01a1e10280807021a223242526272829",
            "createdAtMs": 1_794_776_400_000_i64,
            "endpointId": "endpoint_01a1e10280807adb9cdddedfe0e1e2e3",
            "importRunId": "importrun_01010101010101010101010101010101",
            "newStreams": 3,
            "reader": "ritornelctl 0.1.0",
            "recordsHash": "b9ab8ea9a6e4ff53d673d85f066fd7f107de680495db68a589ab888c26470bd4",
            "streams": 3,
            "undoneAtMs": 1_794_776_400_000_i64,
        })
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(run_streams.lines().next().unwrap()).unwrap(),
        serde_json::json!({
            "endpointId": "endpoint_01a1e10280807adb9cdddedfe0e1e2e3",
            "externalKey": concat!(
                "7370313a313739343736353830323030303a",
                "3230303030303a50617065724b697465733a30"
            ),
            "importRunId": "importrun_01010101010101010101010101010101",
        })
    );
    let manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(scratch.path().join("manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["version"], crate::EXPORT_VERSION);
}

#[test]
fn a_row_a_later_archive_spells_otherwise_keeps_the_record_it_was_stored_with() {
    let rig = rig();
    let first = stream(T0 - 3 * HOUR, 200_000, "Paper Kites");
    apply(&rig, 1, vec![first.clone()]);
    let stored = rig.one("SELECT record FROM history_observation WHERE kind = 'stream_import'");
    let mut respelled = first.clone();
    respelled.album = Some("Tin Weather (Deluxe)".to_owned());
    let report = rig
        .library
        .history()
        .stream_dry_run(vec![respelled.clone()])
        .unwrap();
    assert_eq!(report.respelled, 1);
    assert_eq!(report.years[0].already_stored, 1);
    let again = apply(&rig, 2, vec![respelled]);
    assert_eq!(again.new_streams, 0);
    assert_eq!(
        rig.one("SELECT record FROM history_observation WHERE kind = 'stream_import'"),
        stored
    );
    assert_eq!(rig.one("SELECT count(*) FROM history_ingest_conflict"), "0");
}

#[test]
fn a_later_reader_says_again_what_a_stream_played_on_and_stores_no_row() {
    use ritornel_contract::{HardwareKind, PlayedVia};
    let rig = rig();
    let first = stream(T0 - 3 * HOUR, 200_000, "Paper Kites");
    apply(&rig, 1, vec![first.clone()]);
    let device = "SELECT coalesce(platform, '-') || ' ' || coalesce(hardware_kind, '-') || ' ' || \
                  coalesce(via, '-') || ' ' || run_id FROM import_run_stream \
                  ORDER BY run_id DESC LIMIT 1";
    assert_eq!(rig.one(device), "mac computer app 1");
    let payload = rig.one("SELECT record FROM history_observation WHERE kind = 'stream_import'");
    assert!(!payload.contains("mac"), "{payload}");
    let plays = "SELECT group_concat(hex(public_uuid), ',' ORDER BY public_uuid) FROM play_event";
    let played = rig.one(plays);
    // A later reader says the same row otherwise, and Spotify marks it
    // skipped where it did not before: it is the same stream, which keeps
    // its record and its plays, and is said to have played on what the
    // later run says.
    let mut later = first;
    later.platform = None;
    later.hardware_kind = Some(HardwareKind::Speaker);
    later.via = Some(PlayedVia::Cast);
    later.skipped = Some(true);
    let again = apply(&rig, 2, vec![later.clone()]);
    assert_eq!(again.new_streams, 0);
    assert_eq!(rig.one(device), "- speaker cast 2");
    assert_eq!(
        rig.one("SELECT record FROM history_observation WHERE kind = 'stream_import'"),
        payload
    );
    assert_eq!(
        rig.one("SELECT count(*) FROM history_observation WHERE kind = 'stream_import'"),
        "1"
    );
    assert_eq!(rig.one(plays), played);
    // Undone and the same archive applied again, by the same words: the run
    // that said them now is the one named, and the archive has its hash.
    undo(&rig, 2);
    apply(&rig, 3, vec![later]);
    assert_eq!(rig.one(device), "- speaker cast 3");
    assert_eq!(
        rig.one("SELECT count(DISTINCT records_hash) FROM import_run WHERE id IN (2, 3)"),
        "1"
    );
}

#[test]
fn a_stored_stream_and_a_runs_rows_are_never_changed_or_removed() {
    let rig = rig();
    apply(&rig, 1, vec![stream(T0 - 3 * HOUR, 200_000, "Paper Kites")]);
    for sql in [
        "UPDATE history_observation SET record = '{}' WHERE kind = 'stream_import'",
        "DELETE FROM history_observation WHERE kind = 'stream_import'",
        "UPDATE import_run SET streams = 9",
        "DELETE FROM import_run",
        "UPDATE import_run SET state = 'applied'",
        "UPDATE import_run SET state = 'undone', undone_at_ms = NULL",
        "UPDATE import_run_stream SET rev = 0",
        "DELETE FROM import_run_stream",
    ] {
        let refused = rig.library.write(
            WriteRequest {
                method: "test.tamper",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                write.connection().execute(sql, [])?;
                Ok(String::new())
            },
        );
        assert!(refused.is_err(), "{sql}");
    }
}

/// The recording a Spotify track is bound to, by its title, or 0.
fn track_bound(rig: &Rig, title: &str) -> String {
    rig.one(&format!(
        "SELECT coalesce(current_recording_id, 0) FROM source_item
         WHERE item_kind = 'spotify_track' AND provider_key = 'spotify:track:{}'",
        title.replace(' ', "")
    ))
}

#[test]
fn a_tracks_names_are_its_newest_stream_in_force_and_go_with_its_runs() {
    let rig = rig();
    // Run 1 heard Paper Kites from the invented album, and binds it.
    apply(&rig, 1, vec![stream(T0 - 3 * HOUR, 200_000, "Paper Kites")]);
    let bound = track_bound(&rig, "Paper Kites");
    assert_ne!(bound, "0");
    // Run 2 heard it later from another record, which fits no album of
    // the song: its newest stream holds it back.
    let mut later = stream(T0 - HOUR, 200_000, "Paper Kites");
    later.album = Some("A Record It Is Not On".to_owned());
    apply(&rig, 2, vec![later]);
    assert_eq!(track_bound(&rig, "Paper Kites"), "0");
    // Undone, run 1's names are the newest in force again.
    undo(&rig, 2);
    assert_eq!(track_bound(&rig, "Paper Kites"), bound);
    // With no stream in force, the binding the matcher made is released.
    undo(&rig, 1);
    assert_eq!(track_bound(&rig, "Paper Kites"), "0");
    assert_eq!(
        rig.one(
            "SELECT count(*) FROM placement p JOIN source_item si ON si.id = p.source_item_id
             WHERE si.item_kind = 'spotify_track'"
        ),
        "0"
    );
}

#[test]
fn of_two_streams_that_ended_together_the_names_decide_whichever_came_first() {
    let mut there = stream(T0 - HOUR, 200_000, "Paper Kites");
    there.reason_end = Some("endplay".to_owned());
    let mut elsewhere = stream(T0 - HOUR, 200_000, "Paper Kites");
    elsewhere.album = Some("A Record It Is Not On".to_owned());
    // One archive reports the stream twice, with other fields; whichever row
    // comes first, both are stored.
    let first = rig();
    apply(&first, 1, vec![there.clone(), elsewhere.clone()]);
    let second = rig();
    apply(&second, 1, vec![elsewhere, there]);
    assert_eq!(
        first.one("SELECT count(*) FROM history_observation WHERE kind = 'stream_import'"),
        "2"
    );
    // "A Record It Is Not On" sorts before "Tin Weather": its names win in
    // both, and hold the track back.
    assert_eq!(track_bound(&first, "Paper Kites"), "0");
    assert_eq!(track_bound(&second, "Paper Kites"), "0");
}

#[test]
fn the_owners_binding_of_a_track_is_never_judged_again() {
    let rig = rig();
    let mut elsewhere = stream(T0 - HOUR, 200_000, "Paper Kites");
    elsewhere.album = Some("A Record It Is Not On".to_owned());
    apply(&rig, 1, vec![elsewhere]);
    assert_eq!(track_bound(&rig, "Paper Kites"), "0");
    // The owner says which song it is.
    rig.library
        .write(
            WriteRequest {
                method: "test.own",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            |write| {
                let connection = write.connection();
                let item: i64 = connection.query_row(
                    "SELECT id FROM source_item WHERE provider_key = 'spotify:track:PaperKites'",
                    [],
                    |row| row.get(0),
                )?;
                let (recording, appearance): (i64, i64) = connection.query_row(
                    "SELECT recording_id, id FROM track
                     WHERE display_title = 'Paper Kites'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                connection.execute(
                    "INSERT INTO placement
                       (source_item_id, recording_id, track_id, method, by_user, rev)
                     VALUES (?1, ?2, ?3, 'user', 1, ?4)",
                    (item, recording, appearance, write.rev()),
                )?;
                connection.execute(
                    "UPDATE source_item SET current_recording_id = ?2 WHERE id = ?1",
                    (item, recording),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    let owned = track_bound(&rig, "Paper Kites");
    assert_ne!(owned, "0");
    assert_eq!(rig.library.history().match_library().unwrap(), 0);
    // Undone, no stream names it, and the owner's binding stays.
    undo(&rig, 1);
    assert_eq!(track_bound(&rig, "Paper Kites"), owned);
}

/// A rebuild's dry run: how many plays it would change.
fn rebuild_changes(rig: &Rig) -> String {
    rig.library
        .history()
        .rebuild_history(
            WriteRequest {
                method: "history.rebuild",
                command: None,
                client: None,
            },
            true,
            |rebuilt| rebuilt.changed.to_string(),
        )
        .unwrap()
}

#[test]
fn scrobbles_that_arrive_after_their_streams_join_them_as_a_rebuild_would() {
    let rig = rig();
    let mut skipped = stream(T0 - HOUR, 12_000, "Salt Road");
    skipped.reason_end = Some("fwdbtn".to_owned());
    apply(
        &rig,
        1,
        vec![
            stream(T0 - 3 * HOUR + 2000, 200_000, "Paper Kites"),
            stream(T0 - 2 * HOUR, 180_000, "Lanternfish"),
            stream(T0 - 2 * HOUR, 180_000, "Lanternfish"),
            skipped,
            stream(T0 - HOUR + 60_000, 250_000, "Salt Road (Live)"),
            stream(T0 - 5 * HOUR, 200_000, "Harbour Lights"),
            stream(T0 - 6 * HOUR, 200_000, "Night Ferry (Remastered)"),
        ],
    );
    // Alone, the short skip does not count, and the rest count by their
    // tracks' lengths.
    assert_eq!(
        rig.one(
            "SELECT group_concat(pe.outcome || ':' || pe.counts, ',' ORDER BY pe.event_at_ms)
             FROM play_event pe"
        ),
        "listened:1,listened:1,listened:1,listened:1,skipped:0,listened:1"
    );
    assert_eq!(rebuild_changes(&rig), "0");

    // The scrobbles come later, with a sync: two join their streams at
    // their start, one stamped near its stream's end joins it, one whose
    // title Spotify spelled otherwise joins its stream, and one, of a
    // track Spotify did not play, stands alone.
    rig.ingest(&batch(
        vec![
            record(T0 - 6 * HOUR + 3000, "Moss Arcade", "Night Ferry", 0),
            record(T0 - 5 * HOUR + 190_000, "Moss Arcade", "Harbour Lights", 0),
            record(T0 - 3 * HOUR, "Moss Arcade", "Paper Kites", 0),
            record(T0 - 2 * HOUR + 3000, "Moss Arcade", "Lanternfish", 0),
            record(T0 - 30 * 60_000, "Somebody Else", "Not Here", 0),
        ],
        T0 - 7 * HOUR,
        T0,
    ));
    let joined = |how: &str| {
        rig.one(&format!(
            "SELECT count(*) FROM play_event_observation WHERE joined_by = '{how}'"
        ))
    };
    assert_eq!(
        (
            joined("start"),
            joined("repeat"),
            joined("during"),
            joined("renamed")
        ),
        ("2".into(), "1".into(), "1".into(), "1".into())
    );
    assert_eq!(rig.one("SELECT count(*) FROM play_event"), "7");
    // Where the names disagree, the stream's track speaks for the play.
    assert_eq!(
        rig.one(
            "SELECT si.provider_key FROM play_event pe
             JOIN source_item si ON si.id = pe.source_item_id
             JOIN play_event_observation peo ON peo.play_event_id = pe.id
             WHERE peo.joined_by = 'renamed'"
        ),
        "spotify:track:NightFerry(Remastered)"
    );
    // A joined play is dated by its stream, from its end, and counts by the
    // scrobble's verdict.
    assert_eq!(
        rig.one(
            "SELECT pe.time_anchor || ':' || pe.count_basis || ':' || pe.played_ms
             FROM play_event pe JOIN play_event_observation peo ON peo.play_event_id = pe.id
             WHERE peo.joined_by = 'start' ORDER BY pe.event_at_ms LIMIT 1"
        ),
        "end:source_verdict:200000"
    );
    // The report tells the four joined to streams from an echo, and counts
    // as the account's plays only the one that stands alone.
    let report = rig
        .library
        .history()
        .import_report(rig.account, 10)
        .unwrap();
    assert_eq!(
        (report.plays, report.echoes, report.joined_to_streams),
        (1, 0, 4)
    );
    // What the sync derived is what a rebuild derives.
    assert_eq!(rebuild_changes(&rig), "0");
}

#[test]
fn a_scrobble_just_after_a_long_stream_joins_it_as_a_rebuild_would() {
    let rig = rig();
    apply(
        &rig,
        1,
        vec![stream(T0 - 3 * HOUR, 2 * HOUR, "Night Ferry")],
    );
    rig.ingest(&batch(
        vec![record(T0 - HOUR + 5000, "Moss Arcade", "Night Ferry", 0)],
        T0 - 3 * HOUR,
        T0,
    ));
    assert_eq!(
        rig.one("SELECT count(*) FROM play_event_observation WHERE joined_by = 'during'"),
        "1"
    );
    assert_eq!(rig.one("SELECT count(*) FROM play_event"), "1");
    assert_eq!(rebuild_changes(&rig), "0");
}

#[test]
fn a_correction_by_time_finds_a_joined_scrobble_by_its_own_stamp() {
    let rig = rig();
    // The stream began eight seconds before its scrobble was stamped.
    apply(
        &rig,
        1,
        vec![stream(T0 - HOUR - 8000, 200_000, "Lanternfish")],
    );
    rig.ingest(&batch(
        vec![record(T0 - HOUR, "Moss Arcade", "Lanternfish", 0)],
        T0 - 2 * HOUR,
        T0,
    ));
    let endpoint = rig.library.account_endpoint(rig.account).unwrap();
    let (recording, row): (Id, String) = rig
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT r.public_uuid, r.id FROM recording r
                 JOIN track ta ON ta.recording_id = r.id
                 WHERE ta.display_title = 'Paper Kites'",
                [],
                |row| {
                    Ok((
                        Id::from_bytes(row.get(0)?),
                        row.get::<_, i64>(1)?.to_string(),
                    ))
                },
            )?)
        })
        .unwrap();
    // The account's plays from the scrobble's stamp on, which the stream's
    // start is before, are of another song.
    rig.library
        .history()
        .set_observation_recording(
            WriteRequest {
                method: "history.setRecording",
                command: None,
                client: None,
            },
            crate::CorrectionTargets::Window {
                endpoint,
                from_ms: Some(T0 - HOUR),
                to_ms: Some(T0 - HOUR + 1000),
                source_item: None,
            },
            Some(recording),
            None,
            None,
        )
        .unwrap();
    assert_eq!(rig.one("SELECT count(*) FROM play_event"), "1");
    assert_eq!(rig.one("SELECT recording_id FROM play_event"), row);
    assert_eq!(rebuild_changes(&rig), "0");
}

#[test]
fn a_dry_run_of_an_archive_in_force_promises_the_plays_there_are() {
    let rig = rig();
    let archive = vec![
        stream(T0 - 2 * HOUR, 250_000, "Paper Kites"),
        stream(T0 - HOUR, 250_000, "Lanternfish"),
    ];
    apply(&rig, 1, archive.clone());
    let report = rig.library.history().stream_dry_run(archive).unwrap();
    let total = |of: fn(&ritornel_contract::ImportYear) -> u64| {
        report.years.iter().map(of).sum::<u64>().to_string()
    };
    let plays = rig.one("SELECT count(*) FROM play_event WHERE excluded = 0");
    assert_eq!(total(|year| year.plays_before), plays);
    assert_eq!(total(|year| year.plays_after), plays);
}

#[test]
fn a_later_archive_can_give_a_track_its_length_and_undoing_it_takes_it_away() {
    let rig = rig();
    // Left after 100 seconds, with no stream of its track that ran to its
    // end: there is no length to judge it by.
    let mut left = stream(T0 - 5 * HOUR, 100_000, "Night Ferry");
    left.reason_end = Some("endplay".to_owned());
    apply(&rig, 1, vec![left.clone()]);
    let judged = "SELECT outcome || ':' || counts FROM play_event ORDER BY event_at_ms LIMIT 1";
    assert_eq!(rig.one(judged), "unknown:0");
    // A later archive holds it and the track played to its end, three
    // minutes long: half of that was heard.
    apply(
        &rig,
        2,
        vec![
            left,
            stream(T0 - 3 * HOUR, 180_000, "Night Ferry"),
            stream(T0 - 2 * HOUR, 180_000, "Night Ferry"),
        ],
    );
    assert_eq!(rig.one(judged), "listened:1");
    assert_eq!(rebuild_changes(&rig), "0");
    undo(&rig, 2);
    assert_eq!(rig.one(judged), "unknown:0");
    assert_eq!(rebuild_changes(&rig), "0");
}

#[test]
fn no_play_a_stream_speaks_for_is_ever_scrobbled() {
    let rig = rig();
    apply(&rig, 1, vec![stream(T0 - HOUR, 250_000, "Paper Kites")]);
    assert_eq!(
        rig.one("SELECT counts FROM play_event WHERE recording_id IS NOT NULL"),
        "1"
    );
    assert_eq!(
        rig.library
            .history()
            .plan_deliveries(rig.account, 0)
            .unwrap(),
        0
    );
}

/// Holds the library writer thread via a channel, spawns a guarded write so it
/// queues behind the blocker, cancels the job while queued, releases the writer,
/// and returns the guarded write's result.
fn cancel_while_queued<T: Send + 'static>(
    library: &LibraryStore,
    server: &crate::ServerStore,
    job: &crate::Job,
    cancel_key: u8,
    write: impl FnOnce() -> Result<T, Error> + Send,
) -> Result<T, Error> {
    struct Release(Option<std::sync::mpsc::Sender<()>>);
    impl Drop for Release {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }

    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (queued_tx, queued_rx) = std::sync::mpsc::sync_channel(1);
    std::thread::scope(|scope| {
        let holder = scope.spawn(move || {
            library
                .run_on_writer_for_test(move |_| {
                    let _ = held_tx.send(());
                    let _ = release_rx.recv();
                    Ok(())
                })
                .unwrap();
        });
        let release = Release(Some(release_tx));
        held_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the writer blocker never started");
        library.notify_next_enqueue_for_test(queued_tx);
        let writer = scope.spawn(write);
        queued_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the guarded write never queued on the library writer");
        let cancelled = server
            .cancel_job(
                crate::Command {
                    id: Id::from_bytes([cancel_key; 16]),
                    fingerprint: crate::Fingerprint::of("jobs.cancel", b"{}"),
                },
                "jobs.cancel",
                job.public_id,
            )
            .unwrap()
            .unwrap();
        assert_eq!(cancelled.state, crate::JobState::Canceling);
        drop(release);
        holder.join().unwrap();
        writer.join().unwrap()
    })
}

#[test]
fn cancellation_while_queued_on_the_library_writer_aborts_apply_undo_and_ingest() {
    let rig = rig();
    let server = crate::ServerStore::open_in_memory(
        Arc::new(FixedClock::at(T0)),
        Arc::new(CountingEntropy::default()),
    )
    .unwrap();
    server.ensure_identity("desk").unwrap();
    let claim = |kind: &'static str, key: u8| {
        server
            .start_job(
                crate::Command {
                    id: Id::from_bytes([key; 16]),
                    fingerprint: crate::Fingerprint::of(kind, &[key]),
                },
                kind,
                crate::NewJob {
                    kind,
                    dedupe_key: format!("k-{key}"),
                    target_kind: "import_run",
                    target: Id::from_bytes([key; 16]),
                    params_json: "{}".to_owned(),
                    session: None,
                },
            )
            .unwrap();
        let job = server
            .claim_job(Id::from_bytes([0xb0; 16]))
            .unwrap()
            .unwrap();
        let cancel = server
            .job_cancel(job.id, Arc::new(std::sync::atomic::AtomicBool::new(false)))
            .unwrap();
        (job, cancel)
    };

    // 1. Spotify apply cancelled while queued behind an active writer.
    let (apply_job, apply_cancel) = claim("imports.apply", 11);
    let rev_before = rig.library.meta().unwrap().revision;
    let run_id = Id::from_bytes([0x41; 16]);
    let outcome = cancel_while_queued(&rig.library, &server, &apply_job, 12, || {
        rig.library.history().apply_streams_guarded(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            run_id,
            vec![stream(T0 - HOUR, 250_000, "Paper Kites")],
            "ritornelctl 0.1.0".to_owned(),
            apply_cancel,
        )
    });
    assert!(
        matches!(outcome, Err(Error::JobStopped(crate::JobStop::Cancelled))),
        "{outcome:?}"
    );
    assert_eq!(rig.library.meta().unwrap().revision, rev_before);
    assert_eq!(rig.one("SELECT count(*) FROM history_observation"), "0");
    assert!(rig.library.history().stored_run(run_id).unwrap().is_none());

    // 2. Spotify undo cancelled while queued behind an active writer.
    apply(&rig, 2, vec![stream(T0 - HOUR, 250_000, "Paper Kites")]);
    let rev_after_apply = rig.library.meta().unwrap().revision;
    let applied_run = Id::from_bytes([2; 16]);
    let (undo_job, undo_cancel) = claim("imports.undo", 21);
    let outcome = cancel_while_queued(&rig.library, &server, &undo_job, 22, || {
        rig.library.history().undo_streams_guarded(
            WriteRequest {
                method: crate::UNDO_METHOD,
                command: None,
                client: None,
            },
            applied_run,
            undo_cancel,
        )
    });
    assert!(
        matches!(outcome, Err(Error::JobStopped(crate::JobStop::Cancelled))),
        "{outcome:?}"
    );
    assert_eq!(rig.library.meta().unwrap().revision, rev_after_apply);
    assert!(
        rig.library
            .history()
            .stored_run(applied_run)
            .unwrap()
            .unwrap()
            .in_force
    );

    // 3. Last.fm batch ingest cancelled while queued behind an active writer.
    let (sync_job, sync_cancel) = claim("lastfm.sync", 31);
    let obs_before = rig.one("SELECT count(*) FROM history_observation");
    let batch = Batch {
        records: vec![record(T0 - 2 * HOUR, "Calla Brandt", "Low Tide", 1)],
        span: Span {
            from_ms: T0 - 3 * HOUR,
            to_ms: T0,
        },
        cursor: r#"{"readBefore":1}"#.to_owned(),
    };
    let outcome = cancel_while_queued(&rig.library, &server, &sync_job, 32, || {
        rig.library.history().ingest_guarded(
            Observations::Imports {
                account: rig.account,
                batch: &batch,
                full: false,
            },
            None,
            sync_cancel,
        )
    });
    assert!(
        matches!(outcome, Err(Error::JobStopped(crate::JobStop::Cancelled))),
        "{outcome:?}"
    );
    assert_eq!(rig.library.meta().unwrap().revision, rev_after_apply);
    assert_eq!(
        rig.one("SELECT count(*) FROM history_observation"),
        obs_before
    );
}

/// Every play, by its ID, with the observations it is of: all a rebuild
/// could change of it but its row and the revision it was written at.
fn plays_by_id(rig: &Rig) -> Vec<String> {
    rig.library
        .read(|connection| {
            let columns: Vec<String> = connection
                .prepare(
                    "SELECT 'quote(pe.\"' || name || '\")' FROM pragma_table_info('play_event')
                     WHERE name NOT IN ('id', 'rev')",
                )?
                .query_map([], |row| row.get(0))?
                .collect::<Result<_, _>>()?;
            let mut statement = connection.prepare(&format!(
                "SELECT concat_ws(',', {},
                        (SELECT group_concat(peo.observation_id || peo.role, ' '
                                             ORDER BY peo.observation_id)
                         FROM play_event_observation peo WHERE peo.play_event_id = pe.id))
                 FROM play_event pe ORDER BY pe.public_uuid",
                columns.join(", ")
            ))?;
            let rows = statement.query_map([], |row| row.get(0))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap()
}

/// What every play was heard as, by its ID, and every name heard: all a
/// rebuild could change of them but their rows and revisions.
fn heard_by_id(rig: &Rig) -> Vec<String> {
    rig.library
        .read(|connection| {
            let mut statement = connection.prepare(
                "SELECT 'artist ' || hex(pe.public_uuid) || ' ' || concat_ws(',', h.artist_id,
                        h.name_key, l.spelling, l.listener_id, l.counted, l.local_date_ymd,
                        l.event_at_ms)
                 FROM play_event_artist l JOIN play_event pe ON pe.id = l.play_event_id
                 JOIN heard_artist h ON h.id = l.heard_artist_id
                 UNION ALL
                 SELECT 'album ' || hex(pe.public_uuid) || ' ' || concat_ws(',', h.release_group_id,
                        a.name_key, h.name_key, pe.album_spelling, pe.listener_id,
                        pe.counts AND NOT pe.excluded, pe.local_date_ymd, pe.event_at_ms)
                 FROM play_event pe
                 JOIN heard_album h ON h.id = pe.heard_album_id
                 LEFT JOIN heard_artist a ON a.id = h.heard_artist_id
                 UNION ALL
                 SELECT 'heard artist ' || concat_ws(',', artist_id, name_key, name,
                        library_artist_id)
                 FROM heard_artist
                 UNION ALL
                 SELECT 'heard album ' || concat_ws(',', h.release_group_id, a.name_key,
                        h.name_key, h.name, h.library_group_id)
                 FROM heard_album h LEFT JOIN heard_artist a ON a.id = h.heard_artist_id
                 ORDER BY 1",
            )?;
            let rows = statement.query_map([], |row| row.get(0))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap()
}

/// Derives every play again by `rule`, and says how many changed.
fn rebuild_by(rig: &Rig, rule: ritornel_domain::history::PlayRule) -> Result<i64, Error> {
    rebuild_history_by(
        &rig.library.history(),
        WriteRequest {
            method: "history.rebuild",
            command: None,
            client: None,
        },
        false,
        rule,
        |rebuilt| rebuilt.changed.to_string(),
    )
    .map(|changed| changed.parse().unwrap())
}

#[test]
fn rebuilding_in_batches_ends_where_incremental_derivation_left_every_play() {
    use ritornel_domain::history::PlayRule;
    let rig = rig();
    // More plays than two batches of a rebuild hold, and a stream reported
    // twice.
    let records = (0..1_200)
        .map(|at| {
            record(
                T0 - 100 * HOUR + at * 240_000,
                "Moss Arcade",
                "Paper Kites",
                0,
            )
        })
        .collect();
    rig.ingest(&batch(records, T0 - 101 * HOUR, T0));
    let lantern = stream(T0 - HOUR, 200_000, "Lanternfish");
    apply(&rig, 1, vec![lantern.clone(), lantern]);
    let incremental = plays_by_id(&rig);
    assert_eq!(incremental.len(), 1_201);
    let heard = heard_by_id(&rig);
    assert!(heard.len() > 2 * 1_201, "{}", heard.len());

    // Derived again, nothing changes.
    assert_eq!(rebuild_by(&rig, PlayRule::CURRENT).unwrap(), 0);
    assert_eq!(plays_by_id(&rig), incremental);
    assert_eq!(heard_by_id(&rig), heard);
    // Under another rule, every play is judged by it, and under this rule
    // again, every play is as incremental derivation left it.
    let other = PlayRule {
        version: PlayRule::CURRENT.version + 1,
        ..PlayRule::CURRENT
    };
    assert_eq!(rebuild_by(&rig, other).unwrap(), 1_201);
    assert_ne!(plays_by_id(&rig), incremental);
    assert_eq!(rebuild_by(&rig, PlayRule::CURRENT).unwrap(), 1_201);
    assert_eq!(plays_by_id(&rig), incremental);
    assert_eq!(heard_by_id(&rig), heard);
    assert_eq!(
        rig.one("SELECT history_rebuild_pending FROM library_meta"),
        "0"
    );
}

#[test]
fn full_reads_refuse_until_plays_are_whole_as_exports_do() {
    let rig = rig();
    rig.ingest(&first_batch());
    // A rebuild under way, as one cut off leaves it.
    rig.library
        .write(
            WriteRequest {
                method: "test.pending",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            |write| {
                write
                    .connection()
                    .execute("UPDATE library_meta SET history_rebuild_pending = 1", [])?;
                Ok(String::new())
            },
        )
        .unwrap();
    let full_read = || {
        rig.library.history().ingest(Observations::Imports {
            account: rig.account,
            batch: &first_batch(),
            full: true,
        })
    };
    let into = crate::testing::Scratch::new();
    let export = || rig.library.history().export_record(into.path(), T0);
    assert!(matches!(full_read(), Err(Error::HistoryRebuilding)));
    assert!(matches!(export(), Err(Error::HistoryRebuilding)));
    // The server derives them again when it starts.
    assert!(rig.library.history().history_needs_rebuild().unwrap());

    rebuild_by(&rig, ritornel_domain::history::PlayRule::CURRENT).unwrap();
    assert!(!rig.library.history().history_needs_rebuild().unwrap());
    full_read().unwrap();
    export().unwrap();
}

#[test]
fn scrobbles_are_neither_planned_nor_taken_while_plays_rebuild() {
    let rig = rig();
    rig.ingest(&first_batch());
    let pending = |on: bool| {
        rig.library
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
    pending(true);
    let history = rig.library.history();
    let planned = history.plan_deliveries(rig.account, 0);
    assert!(
        matches!(planned, Err(Error::HistoryRebuilding)),
        "{planned:?}"
    );
    let taken = history.take_due_deliveries(rig.account, 0, 10);
    assert!(matches!(taken, Err(Error::HistoryRebuilding)), "{taken:?}");
    pending(false);
    history.plan_deliveries(rig.account, 0).unwrap();
    history.take_due_deliveries(rig.account, 0, 10).unwrap();
}

#[test]
fn streams_of_one_track_keep_each_its_own_spelling() {
    let rig = rig();
    let mut early = stream(T0 - 5 * HOUR, 200_000, "Night Ferry");
    early.artist = "Calla Brandt".to_owned();
    early.album = Some("Low Tide".to_owned());
    // The same track, under the same URI, as Spotify spelled it later.
    let mut late = early.clone();
    late.ended_at_ms = T0 - 2 * HOUR;
    late.title = "NIGHT FERRY".to_owned();
    late.artist = "CALLA BRANDT".to_owned();
    late.album = Some("LOW TIDE".to_owned());
    apply(&rig, 1, vec![early, late]);
    assert_eq!(
        rig.one("SELECT count(DISTINCT external_key) FROM history_observation"),
        "2"
    );

    let listener = rig
        .library
        .read(|connection| {
            Ok(
                connection.query_row("SELECT public_uuid FROM listener", [], |row| {
                    Ok(Id::from_bytes(row.get(0)?))
                })?,
            )
        })
        .unwrap();
    let shown: Vec<_> = rig
        .library
        .history()
        .recent_plays(listener, 10, None)
        .unwrap()
        .into_iter()
        .map(|play| (play.title, play.artist, play.album))
        .collect();
    let spelled = |title: &str, artist: &str, album: &str| {
        (
            Some(title.to_owned()),
            Some(artist.to_owned()),
            Some(album.to_owned()),
        )
    };
    assert_eq!(
        shown,
        [
            spelled("NIGHT FERRY", "CALLA BRANDT", "LOW TIDE"),
            spelled("Night Ferry", "Calla Brandt", "Low Tide"),
        ]
    );
    // Heard under one name each, as each play spelled it.
    let spellings = "SELECT group_concat(spelling, '|' ORDER BY spelling)";
    assert_eq!(
        rig.one(&format!("{spellings} FROM play_event_artist")),
        "CALLA BRANDT|Calla Brandt"
    );
    assert_eq!(
        rig.one(
            "SELECT group_concat(album_spelling, '|' ORDER BY album_spelling)
             FROM play_event WHERE album_spelling IS NOT NULL"
        ),
        "LOW TIDE|Low Tide"
    );
    assert_eq!(rig.one("SELECT count(*) FROM heard_artist"), "1");
    assert_eq!(rig.one("SELECT count(*) FROM heard_album"), "1");

    let scratch = crate::testing::Scratch::new();
    rig.library
        .history()
        .export_record(scratch.path(), T0)
        .unwrap();
    let observations = std::fs::read_to_string(scratch.path().join("observations.jsonl")).unwrap();
    let mut exported: Vec<String> = observations
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .map(|line| {
            let import = &line["streamImport"];
            format!(
                "{} / {} / {}",
                import["title"], import["artist"], import["album"]
            )
        })
        .collect();
    exported.sort();
    assert_eq!(
        exported,
        [
            r#""NIGHT FERRY" / "CALLA BRANDT" / "LOW TIDE""#,
            r#""Night Ferry" / "Calla Brandt" / "Low Tide""#,
        ]
    );

    // A record keeps what Spotify said of the listen, and nothing of who
    // streamed or what it was played on.
    let records = rig.one("SELECT group_concat(record, char(10)) FROM history_observation");
    for private in [
        "ip_addr",
        "ipAddr",
        "user_agent",
        "userAgent",
        "username",
        "userName",
        "conn_country",
        "connCountry",
        "platform",
        "hardwareKind",
        "\"via\"",
    ] {
        assert!(!records.contains(private), "{private} in {records}");
    }
}

#[test]
fn archive_read_again_after_a_rename_keeps_its_spelling_folding_its_repeats() {
    let rig = rig();
    let kites = stream(T0 - 3 * HOUR, 200_000, "Paper Kites");
    let ferry = stream(T0 - 2 * HOUR, 180_000, "Night Ferry");
    apply(&rig, 1, vec![kites.clone(), kites.clone(), ferry.clone()]);
    let records = "SELECT group_concat(record, char(10) ORDER BY id) FROM history_observation
                   WHERE kind = 'stream_import'";
    let stored = rig.one(records);
    let plays = "SELECT count(*) FROM play_event";
    assert_eq!(rig.one(plays), "2");

    // Spotify has renamed the track since, under the same URI, and a later
    // archive holds a new stream besides.
    let mut renamed = kites;
    renamed.title = "Paper Kites (2026 Remaster)".to_owned();
    let lantern = stream(T0 - HOUR, 190_000, "Lanternfish");
    let again = apply(&rig, 2, vec![renamed.clone(), renamed, ferry, lantern]);
    assert_eq!(again.new_streams, 1);
    let now = rig.one(records);
    assert!(now.starts_with(&stored), "{now}");
    assert!(!now.contains("Remaster"), "{now}");
    assert_eq!(rig.one(plays), "3");
    // Each stream is of one play, and the repeat of the same one.
    assert_eq!(
        rig.one(
            "SELECT count(*) FROM history_observation o WHERE o.kind = 'stream_import'
               AND (SELECT count(*) FROM play_event_observation p
                    WHERE p.observation_id = o.id) <> 1"
        ),
        "0"
    );
    assert_eq!(
        rebuild_by(&rig, ritornel_domain::history::PlayRule::CURRENT).unwrap(),
        0
    );
}

fn lfm_key(prefix: &[u8; 4], at_ms: i64, tag: u8, ordinal: u32) -> Vec<u8> {
    let secs = u64::try_from(at_ms / 1000).unwrap();
    let mut key = Vec::with_capacity(32);
    key.extend_from_slice(prefix);
    key.extend_from_slice(&secs.to_be_bytes());
    key.extend_from_slice(&[tag; 16]);
    key.extend_from_slice(&ordinal.to_be_bytes());
    key
}

fn lfm_record(
    key: Vec<u8>,
    at_ms: i64,
    artist: &str,
    album: Option<&str>,
    title: &str,
) -> ImportRecord {
    ImportRecord {
        source_key: key,
        played_at_ms: at_ms,
        track: TrackText {
            artist: artist.to_owned(),
            album: album.map(str::to_owned),
            title: title.to_owned(),
        },
        ids: Identifiers::default(),
        payload_json: format!(r#"{{"artist":"{artist}","name":"{title}"}}"#),
    }
}

#[test]
fn lfm2_matches_existing_lfm1_across_unicode_normalization_without_writes() {
    let rig = rig();
    let t1 = T0 - 3 * HOUR;
    let t2 = T0 - 2 * HOUR;
    let t3 = T0 - HOUR;
    // Seed pre-upgrade lfm1 observations: ASCII, NFC, and NFD.
    let old = batch(
        vec![
            lfm_record(
                lfm_key(b"lfm1", t1, 1, 0),
                t1,
                "Moss Arcade",
                Some("Tin Weather"),
                "Paper Kites",
            ),
            lfm_record(
                lfm_key(b"lfm1", t2, 2, 0),
                t2,
                "Caf\u{00e9}",
                Some("R\u{00e9}sum\u{00e9}"),
                "Na\u{00ef}ve",
            ),
            lfm_record(
                lfm_key(b"lfm1", t3, 3, 0),
                t3,
                "So\u{0308}ren Lind",
                None,
                "Ma\u{030a}ne",
            ),
        ],
        T0 - 4 * HOUR,
        T0,
    );
    assert_eq!(rig.ingest(&old).new, 3);
    let rev_before = rig.revision();

    // Upgrade to lfm2, flipping NFC -> NFD on t2 and NFD -> NFC on t3.
    let upgraded = batch(
        vec![
            lfm_record(
                lfm_key(b"lfm2", t1, 11, 0),
                t1,
                "Moss Arcade",
                Some("Tin Weather"),
                "Paper Kites",
            ),
            lfm_record(
                lfm_key(b"lfm2", t2, 12, 0),
                t2,
                "Cafe\u{0301}",
                Some("Re\u{0301}sume\u{0301}"),
                "Nai\u{0308}ve",
            ),
            lfm_record(
                lfm_key(b"lfm2", t3, 13, 0),
                t3,
                "S\u{00f6}ren Lind",
                None,
                "M\u{00e5}ne",
            ),
        ],
        T0 - 4 * HOUR,
        T0,
    );
    for full in [false, true] {
        let stored = rig.read(&upgraded, full);
        assert_eq!(
            (stored.new, stored.gone, stored.set_aside),
            (0, 0, 0),
            "full={full}"
        );
        assert_eq!(rig.revision(), rev_before, "full={full}");
    }
    assert_eq!(rig.one("SELECT count(*) FROM history_observation"), "3");
}

#[test]
fn lfm2_imports_previously_nul_collided_sibling_without_duplicating_stored_lfm1() {
    let rig = rig();
    let at = T0 - 2 * HOUR;
    // Before upgrade, only one of two NUL-colliding tracks could be stored under lfm1.
    let old = batch(
        vec![lfm_record(
            lfm_key(b"lfm1", at, 1, 0),
            at,
            "A",
            Some("B\0C"),
            "D",
        )],
        T0 - 4 * HOUR,
        T0,
    );
    assert_eq!(rig.ingest(&old).new, 1);

    // After upgrade, lfm2 gives both tracks distinct keys: the stored one matches
    // its lfm1 row while the distinct sibling is imported once.
    let upgraded = batch(
        vec![
            lfm_record(lfm_key(b"lfm2", at, 11, 0), at, "A", Some("B\0C"), "D"),
            lfm_record(lfm_key(b"lfm2", at, 12, 0), at, "A", Some("B"), "C\0D"),
        ],
        T0 - 4 * HOUR,
        T0,
    );
    let first = rig.ingest(&upgraded);
    assert_eq!((first.new, first.gone), (1, 0));
    assert_eq!(rig.one("SELECT count(*) FROM history_observation"), "2");

    // Subsequent incremental and full syncs are completely idle.
    let rev = rig.revision();
    for full in [false, true] {
        let again = rig.read(&upgraded, full);
        assert_eq!((again.new, again.gone, again.set_aside), (0, 0, 0));
        assert_eq!(rig.revision(), rev);
    }
}

#[test]
fn lfm2_matches_same_second_duplicate_over_lfm1() {
    let rig = rig();
    let at = T0 - 2 * HOUR;
    let old = batch(
        vec![lfm_record(
            lfm_key(b"lfm1", at, 1, 0),
            at,
            "Moss Arcade",
            Some("Tin Weather"),
            "Paper Kites",
        )],
        T0 - 4 * HOUR,
        T0,
    );
    assert_eq!(rig.ingest(&old).new, 1);

    let two = batch(
        vec![
            lfm_record(
                lfm_key(b"lfm2", at, 11, 0),
                at,
                "Moss Arcade",
                Some("Tin Weather"),
                "Paper Kites",
            ),
            lfm_record(
                lfm_key(b"lfm2", at, 11, 1),
                at,
                "Moss Arcade",
                Some("Tin Weather"),
                "Paper Kites",
            ),
        ],
        T0 - 4 * HOUR,
        T0,
    );
    let stored = rig.ingest(&two);
    assert_eq!((stored.new, stored.gone), (1, 0));
    assert_eq!(rig.one("SELECT count(*) FROM history_observation"), "2");
    let again = rig.read(&two, true);
    assert_eq!((again.new, again.gone, again.set_aside), (0, 0, 0));
}

#[test]
fn lfm2_recheck_repairs_shifted_lfm1_across_incremental_read() {
    let rig = rig();
    let at = T0 - 2 * HOUR;
    let shifted = batch(
        vec![
            lfm_record(
                lfm_key(b"lfm1", at, 1, 0),
                at,
                "Caf\u{00e9}",
                None,
                "Na\u{00ef}ve",
            ),
            lfm_record(
                lfm_key(b"lfm1", at, 1, 1),
                at,
                "Caf\u{00e9}",
                None,
                "Na\u{00ef}ve",
            ),
        ],
        T0 - 4 * HOUR,
        T0,
    );
    assert_eq!(rig.ingest(&shifted).new, 2);

    let fixed = batch(
        vec![
            lfm_record(
                lfm_key(b"lfm2", at, 11, 0),
                at,
                "Cafe\u{0301}",
                None,
                "Nai\u{0308}ve",
            ),
            lfm_record(lfm_key(b"lfm2", at, 12, 0), at, "Other", None, "Track"),
        ],
        T0 - 4 * HOUR,
        T0,
    );
    let checked = rig.read(&fixed, true);
    assert_eq!((checked.new, checked.set_aside), (1, 1));
    assert_eq!(
        rig.one("SELECT count(*) FROM play_event WHERE excluded = 0"),
        "2"
    );

    // If Last.fm later lists both Café plays again under lfm2, an
    // intervening incremental read must reserve the set-aside lfm1 row
    // without inserting a 4th observation or reporting a false gone, and
    // the next full sync revokes the shifted_read exclusion cleanly.
    let both_back = batch(
        vec![
            lfm_record(
                lfm_key(b"lfm2", at, 11, 0),
                at,
                "Cafe\u{0301}",
                None,
                "Nai\u{0308}ve",
            ),
            lfm_record(
                lfm_key(b"lfm2", at, 11, 1),
                at,
                "Cafe\u{0301}",
                None,
                "Nai\u{0308}ve",
            ),
            lfm_record(lfm_key(b"lfm2", at, 12, 0), at, "Other", None, "Track"),
        ],
        T0 - 4 * HOUR,
        T0,
    );
    let inc = rig.read(&both_back, false);
    assert_eq!((inc.new, inc.gone, inc.set_aside), (0, 0, 0));
    assert_eq!(
        rig.one("SELECT count(*) FROM history_observation WHERE kind = 'scrobble_import'"),
        "3"
    );
    assert_eq!(
        rig.one("SELECT count(*) FROM play_event WHERE excluded = 0"),
        "2"
    );
    let revoked = rig.read(&both_back, true);
    assert_eq!((revoked.new, revoked.gone, revoked.set_aside), (0, 0, 0));
    assert_eq!(
        rig.one("SELECT count(*) FROM history_observation WHERE kind = 'scrobble_import'"),
        "3"
    );
    assert_eq!(
        rig.one("SELECT count(*) FROM play_event WHERE excluded = 0"),
        "3"
    );
}

#[test]
fn lfm2_relists_album_over_lfm1_without_reimporting_manual_exclude() {
    let rig = rig();
    let t1 = T0 - 3 * HOUR;
    let t2 = T0 - 2 * HOUR;
    let old = batch(
        vec![
            lfm_record(lfm_key(b"lfm1", t1, 1, 0), t1, "Caf\u{00e9}", None, "Song"),
            lfm_record(
                lfm_key(b"lfm1", t2, 2, 0),
                t2,
                "Moss Arcade",
                None,
                "Lanternfish",
            ),
        ],
        T0 - 4 * HOUR,
        T0,
    );
    assert_eq!(rig.ingest(&old).new, 2);
    let t2_obs_id: i64 = rig
        .library
        .read(|db| {
            Ok(db.query_row(
                "SELECT id FROM history_observation WHERE played_at_ms = ?1",
                [t2],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    rig.library
        .write(
            WriteRequest {
                method: "test.exclude",
                command: None,
                client: None,
            }
            .scoped(
                ritornel_store::WriteScope::NonCatalog,
                ritornel_store::InvalidationSet::STATS,
            ),
            move |write| {
                ritornel_history::test_helpers::exclude(
                    write,
                    &[t2_obs_id],
                    "manual exclude",
                    None,
                    ritornel_domain::history::PlayRule::CURRENT,
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let next = batch(
        vec![
            lfm_record(
                lfm_key(b"lfm2", t1, 11, 0),
                t1,
                "Cafe\u{0301}",
                Some("Filled Album"),
                "Song",
            ),
            lfm_record(
                lfm_key(b"lfm2", t2, 12, 0),
                t2,
                "Moss Arcade",
                None,
                "Lanternfish",
            ),
        ],
        T0 - 4 * HOUR,
        T0,
    );
    let stored = rig.ingest(&next);
    assert_eq!((stored.new, stored.gone), (0, 0));
    assert_eq!(
        rig.one("SELECT count(*) FROM history_observation WHERE kind = 'scrobble_import'"),
        "2"
    );
    assert_eq!(
        rig.one("SELECT count(*) FROM play_event WHERE excluded = 0"),
        "1"
    );
}

#[test]
fn lfm2_album_relist_keeps_lower_ordinals_for_new_records() {
    let rig = rig();
    let at = T0 - 2 * HOUR;
    let old = batch(
        vec![lfm_record(
            lfm_key(b"lfm1", at, 1, 0),
            at,
            "So\u{0308}ren Lind",
            None,
            "Ma\u{030a}ne",
        )],
        T0 - 4 * HOUR,
        T0,
    );
    assert_eq!(rig.ingest(&old).new, 1);

    // Two scrobbles with album Sépia (NFD then NFC -> same lfm2 subject, ordinals 0 and 1).
    // Relisting consumes ordinal 1 for the old albumless row and stores ordinal 0.
    let both_with_album = batch(
        vec![
            lfm_record(
                lfm_key(b"lfm2", at, 20, 0),
                at,
                "So\u{0308}ren Lind",
                Some("Se\u{0301}pia"),
                "Ma\u{030a}ne",
            ),
            lfm_record(
                lfm_key(b"lfm2", at, 20, 1),
                at,
                "S\u{00f6}ren Lind",
                Some("S\u{00e9}pia"),
                "M\u{00e5}ne",
            ),
        ],
        T0 - 4 * HOUR,
        T0,
    );
    let stored = rig.ingest(&both_with_album);
    assert_eq!((stored.new, stored.gone), (1, 0));
    assert_eq!(
        rig.one("SELECT count(*) FROM history_observation WHERE kind = 'scrobble_import'"),
        "2"
    );

    // Next read returns the original albumless NFD scrobble and one NFC scrobble
    // with album Sépia (ordinal 0). Both match existing observations with no 3rd play.
    let split_back = batch(
        vec![
            lfm_record(
                lfm_key(b"lfm2", at, 21, 0),
                at,
                "So\u{0308}ren Lind",
                None,
                "Ma\u{030a}ne",
            ),
            lfm_record(
                lfm_key(b"lfm2", at, 20, 0),
                at,
                "S\u{00f6}ren Lind",
                Some("S\u{00e9}pia"),
                "M\u{00e5}ne",
            ),
        ],
        T0 - 4 * HOUR,
        T0,
    );
    for full in [false, true] {
        let next = rig.read(&split_back, full);
        assert_eq!((next.new, next.gone, next.set_aside), (0, 0, 0));
        assert_eq!(
            rig.one("SELECT count(*) FROM history_observation WHERE kind = 'scrobble_import'"),
            "2"
        );
        assert_eq!(
            rig.one("SELECT count(*) FROM play_event WHERE excluded = 0"),
            "2"
        );
    }
}

#[test]
fn lfm2_recheck_keeps_distinct_nfc_nfd_lfm1_rows_on_album_fill() {
    let rig = rig();
    let at = T0 - 2 * HOUR;
    // Two albumless plays in one second stored under distinct lfm1 hashes
    // (NFC vs NFD), both at ordinal 0: not a paging duplicate.
    let old = batch(
        vec![
            lfm_record(lfm_key(b"lfm1", at, 1, 0), at, "Caf\u{00e9}", None, "Song"),
            lfm_record(lfm_key(b"lfm1", at, 2, 0), at, "Cafe\u{0301}", None, "Song"),
        ],
        T0 - 4 * HOUR,
        T0,
    );
    assert_eq!(rig.ingest(&old).new, 2);

    // Full sync after upgrade sees one albumless play and one with its album
    // filled in. Neither lfm1 row is set aside, and relisted matches the album
    // fill-in against the second row.
    let filled = batch(
        vec![
            lfm_record(lfm_key(b"lfm2", at, 11, 0), at, "Caf\u{00e9}", None, "Song"),
            lfm_record(
                lfm_key(b"lfm2", at, 12, 0),
                at,
                "Cafe\u{0301}",
                Some("S\u{00e9}pia"),
                "Song",
            ),
        ],
        T0 - 4 * HOUR,
        T0,
    );
    let synced = rig.read(&filled, true);
    assert_eq!((synced.new, synced.gone, synced.set_aside), (0, 0, 0));
    assert_eq!(
        rig.one("SELECT count(*) FROM history_observation WHERE kind = 'scrobble_import'"),
        "2"
    );
    assert_eq!(
        rig.one("SELECT count(*) FROM play_event WHERE excluded = 0"),
        "2"
    );

    // If Last.fm later lists both albumless again, counts stay at 2 plays.
    let both_albumless = batch(
        vec![
            lfm_record(lfm_key(b"lfm2", at, 11, 0), at, "Caf\u{00e9}", None, "Song"),
            lfm_record(
                lfm_key(b"lfm2", at, 11, 1),
                at,
                "Cafe\u{0301}",
                None,
                "Song",
            ),
        ],
        T0 - 4 * HOUR,
        T0,
    );
    let again = rig.read(&both_albumless, true);
    assert_eq!((again.new, again.gone, again.set_aside), (0, 0, 0));
    assert_eq!(
        rig.one("SELECT count(*) FROM history_observation WHERE kind = 'scrobble_import'"),
        "2"
    );
    assert_eq!(
        rig.one("SELECT count(*) FROM play_event WHERE excluded = 0"),
        "2"
    );
}
