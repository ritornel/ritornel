//! The search index beside commits and other reads, and what a query matches,
//! on invented scrobbles.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use ritornel_store::{InvalidationSet, WriteScope};

use super::*;
use crate::testing::{Rig, T0, TODAY, request};

const MINUTE: i64 = 60_000;
/// How long a test waits for what must happen before it says it never did.
const WAIT: Duration = Duration::from_secs(60);

/// Plays `title` once, `minutes` before now.
fn play(rig: &Rig, minutes: i64, artist: &str, album: &str, title: &str) {
    rig.play(&[(T0 - minutes * MINUTE, artist, album, title)]);
}

fn search(rig: &Rig, query: &str) -> HistorySearchResults {
    rig.history()
        .history_search(rig.listener, params(query), TODAY)
        .unwrap()
}

fn params(query: &str) -> HistorySearchParams {
    HistorySearchParams {
        query: query.to_owned(),
        scope: None,
        limit: None,
    }
}

#[test]
fn interrupted_read_is_a_shutdown_only_when_cancelled() {
    let interrupt = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_INTERRUPT);
    let interrupted = || Error::from(rusqlite::Error::SqliteFailure(interrupt, None));
    let cancelled = AtomicBool::new(false);
    let kept = map_interrupted(interrupted(), &cancelled);
    assert!(matches!(kept, Error::Sqlite(_)), "{kept:?}");
    cancelled.store(true, Ordering::Release);
    let stopped = map_interrupted(interrupted(), &cancelled);
    assert!(
        matches!(stopped, Error::JobStopped(JobStop::Shutdown)),
        "{stopped:?}"
    );
    let other = map_interrupted(Error::NotFound("a listener"), &cancelled);
    assert!(matches!(other, Error::NotFound(_)), "{other:?}");
}

#[test]
fn unbound_song_goes_by_its_first_artist_in_any_order() {
    // A library's artist comes before one only scrobbles name.
    let (library, scrobbled) = ((false, 9), (true, 2));
    for rows in [[library, scrobbled], [scrobbled, library]] {
        let mut counts = FastHashMap::default();
        for row in rows {
            record_unbound_hit(&mut counts, 1, row);
        }
        let count = counts.get(&1).unwrap();
        assert_eq!((count.plays, count.artist_row), (2, library));
    }
}

#[test]
fn index_built_from_old_snapshot_is_not_kept() {
    let rig = Rig::new();
    play(&rig, 30, "Rhea Prieto", "Low Fog", "Driftwood");
    let query = params("lanternfish");
    let cache = rig.library.search_cache();

    let old = rig
        .history()
        .read_snapshot(|connection| {
            // The first read fixes the snapshot, and the play lands after it.
            revision(connection)?;
            play(&rig, 20, "Rhea Prieto", "Low Fog", "Lanternfish");
            let validated = validate_search_request(&query)?;
            let turn = Some(cache.build_turn()?);
            read_search(
                connection,
                &cache,
                rig.listener,
                &query,
                validated,
                TODAY,
                turn,
            )
        })
        .unwrap()
        .unwrap();
    assert!(old.songs.is_empty(), "the old snapshot has no such play");

    let new = search(&rig, "lanternfish");
    assert_eq!(new.songs.len(), 1);
    assert_eq!(new.songs[0].heard.plays, 1);
}

#[test]
fn searches_waiting_for_build_hold_no_connection() {
    // More than the read pool has connections.
    const SEARCHES: i64 = 6;
    let rig = Rig::new();
    play(&rig, 30, "Rhea Prieto", "Low Fog", "Driftwood");
    // Each search is another listener's, so that the cache says who has come.
    let scoped = request("test.listeners").scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
    rig.library
        .write(scoped, |write| {
            for id in 100..100 + SEARCHES {
                write.connection().execute(
                    "INSERT INTO listener (id, public_uuid, name, rev)
                     VALUES (?1, ?2, 'Invented', ?3)",
                    (id, [id as u8; 16], write.rev()),
                )?;
            }
            Ok(String::new())
        })
        .unwrap();

    let cache = rig.library.search_cache();
    let turn = cache.build_turn().unwrap();
    std::thread::scope(|scope| {
        for id in 100..100 + SEARCHES {
            let history = rig.history();
            scope.spawn(move || {
                let listener = Id::from_bytes([id as u8; 16]);
                history.history_search(listener, params("driftwood"), TODAY)
            });
        }
        let deadline = Instant::now() + WAIT;
        let mut arrived = 0;
        while arrived < SEARCHES as usize && Instant::now() < deadline {
            arrived = cache.active_listeners(Instant::now(), WAIT * 2).len();
            std::thread::yield_now();
        }
        let (answered, recent) = mpsc::sync_channel(1);
        let history = rig.history();
        let listener = rig.listener;
        scope.spawn(move || answered.send(history.recent_plays(listener, 1, None)));
        let recent = recent.recv_timeout(WAIT);
        // Let go before any assertion, or a failure would wait for ever.
        drop(turn);
        assert_eq!(arrived, SEARCHES as usize, "searches held the pool");
        assert_eq!(recent.expect("the read never answered").unwrap().len(), 1);
    });
}

#[test]
fn leading_the_finds_albums_and_songs_as_it_finds_artist() {
    let rig = Rig::new();
    for (minutes, title) in [(10, "Driftwood"), (20, "Lanternfish"), (30, "Paper Kites")] {
        play(&rig, minutes, "Rhea Prieto", "Low Fog", title);
        play(&rig, minutes + 100, "The Glass Pines", "Tin Weather", title);
    }
    for (name, songs) in [
        ("Rhea Prieto", 3),
        ("Glass Pines", 3),
        ("Pines Driftwood", 1),
    ] {
        let bare = search(&rig, name);
        let with_the = search(&rig, &format!("the {name}"));
        assert_eq!(bare.songs.len(), songs, "{name}");
        assert_eq!(bare, with_the, "{name}");
    }
    let found = search(&rig, "the Rhea Prieto").totals;
    assert_eq!((found.artists, found.albums, found.songs), (1, 1, 3));
}

#[test]
fn kinds_share_one_answer_and_fill_it() {
    let sizes = |artists: &[usize], albums: &[usize], songs: &[usize]| {
        [artists.to_vec(), albums.to_vec(), songs.to_vec()]
    };
    for (found, room, fit) in [
        // All of it fits, however unlike the kinds are, to the last byte.
        (sizes(&[5], &[], &[90, 90, 90]), 277, [1, 0, 3]),
        (sizes(&[5], &[], &[90, 90, 90]), 276, [1, 0, 2]),
        // A kind's first row comes before another's second.
        (sizes(&[40, 40], &[40, 40], &[40, 40]), 125, [1, 1, 1]),
        (sizes(&[40, 40], &[40, 40], &[40, 40]), 161, [2, 1, 1]),
        // One row too many ends its own kind and no other.
        (sizes(&[10, 99, 1], &[10, 10, 10], &[10]), 60, [1, 3, 1]),
        // The first row of all is there, and is the only one past the room.
        (sizes(&[500, 1], &[500], &[500]), 100, [1, 0, 0]),
        (sizes(&[], &[500], &[1]), 100, [0, 1, 0]),
        (sizes(&[], &[], &[]), 100, [0, 0, 0]),
    ] {
        assert_eq!(
            rows_of_each_that_fit(&found, room),
            fit,
            "{found:?} in {room}"
        );
    }
}
