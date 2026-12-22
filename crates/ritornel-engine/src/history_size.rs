//! History at the size of a long listening history: 250,000 plays (~50,000
//! distinct songs, ~20,000 albums, ~10,000 artists, mostly unbound with a
//! long tail played once or twice) against an invented library of ~12,000
//! recordings. It measures what a wall and a page ask
//! of history with no rollup table, the counts of every song and one
//! artist's plays by year ("Queries" in docs/internals/history.md), History's
//! lists of what was heard and what a change to the catalog adds, and
//! checks a small history gives the same answers as counting by hand.
//!
//! The measurement is slow to set up, so it is ignored by default. Run it
//! with
//!
//! ```text
//! cargo test --release -p ritornel-engine imported_size -- --ignored --nocapture
//! ```

// What it measured is printed for whoever runs it.
#![allow(clippy::print_stderr)]

mod answers;

use std::time::Instant;

use ritornel_source::{Batch, Identifiers, ImportRecord, Span, TrackText};
use ritornel_store::{InvalidationSet, WriteScope};

use std::sync::Arc;

use crate::invent::testing::NOW;
use crate::invent::{Invented, Plan};
use crate::testing::{FixedClock, Scratch};
use crate::{
    Error, Id, IngestOutcome, LibraryStore, Observations, OsEntropy, ServerStore, Today,
    WriteRequest, ZonePeriodRow,
};

impl LibraryStore {
    /// How often `listener` played each recording, and when last, in one
    /// pass: what the Songs view and a wall read. Only plays that count
    /// and are not excluded, dated or not, from every source. Read through
    /// the partial index on counted plays; there is no rollup table
    /// ("Queries" in docs/internals/history.md).
    fn play_counts(&self, listener: Id) -> Result<Vec<(Id, i64, Option<i64>)>, Error> {
        self.read(move |connection| {
            let mut statement = connection.prepare_cached(
                "SELECT r.public_uuid AS recording, counted.plays, counted.last FROM
                   (SELECT recording_id, count(*) AS plays, max(event_at_ms) AS last
                    FROM play_event
                    WHERE listener_id = (SELECT id FROM listener WHERE public_uuid = ?1)
                      AND counts = 1 AND excluded = 0 AND recording_id IS NOT NULL
                    GROUP BY recording_id) counted
                 JOIN recording r ON r.id = counted.recording_id",
            )?;
            let rows = statement.query_map([listener.as_bytes()], |row| {
                Ok((
                    Id::from_bytes(row.get("recording")?),
                    row.get("plays")?,
                    row.get("last")?,
                ))
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
    }

    /// How often `listener` played one artist's recordings in each year,
    /// by the plays' local dates, oldest year first: the bars on an
    /// artist's page. Only dated plays that count and are not excluded.
    fn artist_plays_by_year(&self, listener: Id, artist: Id) -> Result<Vec<(i64, i64)>, Error> {
        self.read(move |connection| {
            let mut statement = connection.prepare_cached(
                "SELECT pe.local_date_ymd / 10000 AS year, count(*) AS plays FROM play_event pe
                 WHERE pe.listener_id = (SELECT id FROM listener WHERE public_uuid = ?1)
                   AND pe.counts = 1 AND pe.excluded = 0 AND pe.local_date_ymd IS NOT NULL
                   AND pe.recording_id IN (
                     SELECT r.id FROM artist a
                     LEFT JOIN entity_successor sa ON sa.entity_id = a.id
                     JOIN artist_credit_name acn ON acn.artist_id = a.id
                     JOIN recording r ON r.display_artist_credit_id = acn.artist_credit_id
                     WHERE coalesce(sa.successor_id, a.id) = (
                       SELECT coalesce(sa2.successor_id, a2.id) FROM artist a2
                       LEFT JOIN entity_successor sa2 ON sa2.entity_id = a2.id
                       WHERE a2.public_uuid = ?2
                     )
                       AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = r.id))
                 GROUP BY year ORDER BY year",
            )?;
            let rows = statement.query_map((listener.as_bytes(), artist.as_bytes()), |row| {
                Ok((row.get("year")?, row.get("plays")?))
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
    }
}

/// An invented library of `albums` records, its IDs from the system's
/// random numbers: a history this size draws more of them than counted
/// ones can tell apart.
struct Library {
    store: LibraryStore,
    invented: Invented,
    _scratch: Scratch,
}

fn library(albums: usize) -> Library {
    let scratch = Scratch::new();
    let clock = Arc::new(FixedClock::at(NOW));
    let entropy = Arc::new(OsEntropy);
    let servers = ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let (identity, _) = servers.ensure_identity("desk").unwrap();
    let request = WriteRequest {
        method: "library.create",
        command: None,
        client: None,
    };
    let (store, _) =
        LibraryStore::create_in_memory(&identity, request, |_| String::new(), clock, entropy)
            .unwrap();
    let plan = Plan {
        albums,
        seed: 11,
        root: scratch.path().join("root"),
        now_ms: NOW,
        cover_sides: (16, 16),
    };
    let invented = crate::invent::seed(&store, &servers, &plan, |_, _| {}).unwrap();
    Library {
        store,
        invented,
        _scratch: scratch,
    }
}

/// The tracks of the invented library: artist credit, album and title.
fn tracks(library: &LibraryStore) -> Vec<(String, String, String)> {
    library
        .read(|connection| {
            let mut statement = connection.prepare(
                "SELECT ac.display_text, rel.display_title, ta.display_title
                 FROM track ta
                 JOIN artist_credit ac ON ac.id = ta.display_artist_credit_id
                 JOIN release rel ON rel.id = ta.release_id
                 ORDER BY ta.id",
            )?;
            let rows =
                statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap()
}

/// Total distinct unbound songs in the long-tail catalog (~40,000 unbound
/// songs across ~19,100 albums and ~9,650 artists, combining with ~10,000
/// played library recordings to ~50,000 songs, ~20,000 albums, ~10,000 artists).
const UNBOUND_TOP_SONGS: usize = 4_000;
const UNBOUND_MID_SONGS: usize = 10_000;
const UNBOUND_TAIL_SONGS: usize = 26_000;

/// Common realistic artist prefixes (weighted toward common initials S, T, M,
/// B, L, C, R, A plus `"The "` and non-ASCII entries) so prefix queries match
/// thousands of entities as they do on a real listening history.
const ARTIST_LEAD: &[&str] = &[
    "Silver",
    "Star",
    "Stone",
    "Still",
    "Saint",
    "Shadow",
    "Summer",
    "Sound",
    "The Velvet",
    "The Sunday",
    "The Second",
    "The Stranger",
    "The Static",
    "The Golden",
    "The Copper",
    "The Hollow",
    "The Quiet",
    "The Electric",
    "Morning",
    "Midnight",
    "Modern",
    "Moon",
    "Blue",
    "Black",
    "Broken",
    "Bright",
    "Lost",
    "Love",
    "Live",
    "Last",
    "Light",
    "Cold",
    "Clear",
    "Red",
    "River",
    "Rain",
    "Autumn",
    "Amber",
    "Dark",
    "Deep",
    "Paper",
    "Pale",
    "Night",
    "North",
    "Café",
    "Étoile",
    "Björk",
    "Sigur Rós",
    "Mötley",
    "François",
    "Naïve",
    "東京",
];

const ARTIST_TAIL: &[&str] = &[
    "Arcade",
    "Band",
    "Choir",
    "Club",
    "Collective",
    "District",
    "Drift",
    "Echo",
    "Ensemble",
    "Field",
    "Garden",
    "Glass",
    "Harbor",
    "Hearts",
    "Hours",
    "House",
    "Islands",
    "Lines",
    "Lovers",
    "Machines",
    "Motel",
    "Orchestra",
    "Parade",
    "Park",
    "Quartet",
    "Radio",
    "Records",
    "Riders",
    "Rivers",
    "Rooms",
    "Runners",
    "Saints",
    "Shadows",
    "Signals",
    "Sisters",
    "Skies",
    "Society",
    "Songs",
    "Sound",
    "Stars",
    "Station",
    "Stones",
    "Stories",
    "Streets",
    "Strings",
    "Summer",
    "System",
    "Tapes",
    "Theory",
    "Town",
    "Trains",
    "Trio",
    "Union",
    "Valley",
    "Voices",
    "Waves",
    "Weather",
    "Windows",
    "Wire",
    "Works",
    "1975",
    "1984",
    "24",
    "99",
    "808",
    "Noir",
    "Soleil",
    "Rêve",
    "Vague",
    "Lune",
    "Nuit",
    "Ciel",
];

const ALBUM_LEAD: &[&str] = &[
    "Love",
    "Live",
    "Still",
    "Silver",
    "Star",
    "Stone",
    "Strange",
    "Summer",
    "The Last",
    "The Long",
    "The Love",
    "The Midnight",
    "The Silver",
    "The Quiet",
    "Lost",
    "Light",
    "Late",
    "Midnight",
    "Modern",
    "Blue",
    "Black",
    "Bright",
    "Cold",
    "Clear",
    "Red",
    "Rain",
    "Night",
    "Paper",
    "Gold",
    "Open",
    "Café",
    "Été",
    "Rêve",
    "Chanson",
    "Nuit",
    "Lumières",
    "東京",
    "1999",
];

const ALBUM_TAIL: &[&str] = &[
    "Songs",
    "Sessions",
    "Stories",
    "Letters",
    "Nights",
    "Days",
    "Dreams",
    "Lines",
    "Lights",
    "Hours",
    "Memories",
    "Echoes",
    "Rooms",
    "Roads",
    "Skies",
    "Waves",
    "Tapes",
    "Tracks",
    "Notes",
    "Voices",
    "Heart",
    "Home",
    "Time",
    "Fire",
    "Water",
    "Glass",
    "Stone",
    "Gold",
    "Blue",
    "Rain",
    "Snow",
    "Wind",
    "Live",
    "Love",
    "Remastered",
    "Vol. 1",
    "Vol. 2",
    "1984",
    "2001",
    "2024",
];

const ALBUM_TAG: &[&str] = &[
    "",
    "",
    "",
    "",
    "",
    " (Remastered)",
    " (Live)",
    " (Deluxe)",
    " Vol. 2",
    " 1999",
];

/// Common song titles deliberately shared across many different artists.
const SHARED_SONG_TITLES: &[&str] = &[
    "Love Song",
    "Stay",
    "Still Here",
    "Start Again",
    "Starlight",
    "Stone Cold",
    "Summer Rain",
    "Silver Line",
    "Shadow Play",
    "Someday",
    "Stranger Things",
    "Standing Still",
    "Street Lights",
    "Slow Motion",
    "Second Chance",
    "Sweet Dreams",
    "The River",
    "The Last Time",
    "The Long Road",
    "The Love We Made",
    "Time After Time",
    "Live Again",
    "Lost in Time",
    "Long Way Home",
    "Love Me",
    "Last Night",
    "Midnight Train",
    "Modern Love",
    "Blue Rain",
    "Black Water",
    "Broken Glass",
    "Cold Hands",
    "Red Sky",
    "Home",
    "Night Drive",
    "Paper Hearts",
    "Café Lights",
    "Étoile du Nord",
    "Rêve Bleu",
    "Naïve Melody",
    "1984",
    "24 Hours",
];

const SONG_LEAD: &[&str] = &[
    "Still",
    "Star",
    "Stone",
    "Silver",
    "Stay",
    "Start",
    "Stand",
    "Step",
    "Strange",
    "Summer",
    "Shadow",
    "Slow",
    "Soft",
    "Sweet",
    "Small",
    "Second",
    "Love",
    "Live",
    "Lost",
    "Last",
    "Long",
    "Late",
    "Light",
    "Low",
    "The Last",
    "The Love",
    "The Long",
    "The Silver",
    "The Night",
    "The Cold",
    "Midnight",
    "Morning",
    "Modern",
    "Blue",
    "Black",
    "Bright",
    "Cold",
    "Clear",
    "Red",
    "Rain",
    "Night",
    "Paper",
    "Café",
    "Étoile",
    "Rêve",
    "Chanson",
];

const SONG_TAIL: &[&str] = &[
    "Song",
    "Love",
    "Live",
    "Line",
    "Light",
    "Night",
    "Time",
    "Home",
    "Road",
    "Rain",
    "Sky",
    "Heart",
    "Hand",
    "Voice",
    "Room",
    "Door",
    "Window",
    "River",
    "Bridge",
    "Train",
    "Station",
    "Street",
    "Garden",
    "Harbor",
    "Mirror",
    "Shadow",
    "Echo",
    "Signal",
    "Memory",
    "Letter",
    "Story",
    "Dream",
    "Fire",
    "Water",
    "Glass",
    "Stone",
    "Silver",
    "Gold",
    "Blue",
    "Snow",
    "Wind",
    "Wave",
    "Star",
    "Moon",
    "Sun",
    "Hour",
    "Day",
    "Year",
    "Again",
    "Away",
    "Here",
    "Now",
    "Down",
    "Back",
    "Over",
    "Through",
    "1975",
    "1984",
    "1999",
    "2024",
    "Part 1",
    "Part 2",
    "(Live)",
    "(Remastered)",
];

/// Deterministic realistic artist name for `artist_id` (unique across `0..10_000`).
fn unbound_artist_name(artist_id: usize) -> String {
    let lead = ARTIST_LEAD[artist_id % ARTIST_LEAD.len()];
    let q1 = artist_id / ARTIST_LEAD.len();
    let tail = ARTIST_TAIL[q1 % ARTIST_TAIL.len()];
    let q2 = q1 / ARTIST_TAIL.len();
    if q2 == 0 {
        format!("{lead} {tail}")
    } else {
        format!("{lead} {tail} {q2}")
    }
}

/// Deterministic realistic album title for `(artist_id, local_album)`.
fn unbound_album_name(album_id: usize) -> String {
    let lead = ALBUM_LEAD[album_id % ALBUM_LEAD.len()];
    let q1 = album_id / ALBUM_LEAD.len();
    let tail = ALBUM_TAIL[q1 % ALBUM_TAIL.len()];
    let q2 = q1 / ALBUM_TAIL.len();
    let tag = ALBUM_TAG[album_id % ALBUM_TAG.len()];
    if q2 == 0 {
        format!("{lead} {tail}{tag}")
    } else {
        format!("{lead} {tail} {q2}{tag}")
    }
}

/// Deterministic realistic song title for `song`, repeating common titles
/// across different artists while remaining unique within each artist.
fn unbound_song_title(song: usize, within_artist: usize) -> String {
    if within_artist < 2 && song.is_multiple_of(3) {
        let base = SHARED_SONG_TITLES[(song / 3 + within_artist) % SHARED_SONG_TITLES.len()];
        return base.to_owned();
    }
    let mix = song.wrapping_mul(37).wrapping_add(within_artist * 13);
    let lead = SONG_LEAD[mix % SONG_LEAD.len()];
    let tail = SONG_TAIL[(mix / SONG_LEAD.len()) % SONG_TAIL.len()];
    let suffix = match within_artist {
        0..=2 => String::new(),
        3 => " (Live)".to_owned(),
        4 => " (Remastered)".to_owned(),
        n => format!(" No. {n}"),
    };
    let candidate = format!("{lead} {tail}{suffix}");
    if within_artist >= 5 {
        format!("{candidate} #{song}")
    } else {
        candidate
    }
}

/// Maps an unbound song index `0..40_000` consistently to `(artist, album, song)`.
fn unbound_track(song: usize) -> TrackText {
    let (artist_id, album_id, within_artist) = if song < UNBOUND_TOP_SONGS {
        (song / 10, song / 5, song % 10)
    } else if song < UNBOUND_TOP_SONGS + UNBOUND_MID_SONGS {
        let rel = song - UNBOUND_TOP_SONGS;
        (400 + rel / 5, 800 + (rel * 2) / 5, rel % 5)
    } else {
        let rel = (song - UNBOUND_TOP_SONGS - UNBOUND_MID_SONGS) % UNBOUND_TAIL_SONGS;
        let rel_artist = (rel * 7_250) / UNBOUND_TAIL_SONGS;
        (
            2_400 + rel_artist,
            4_800 + rel_artist * 2 + (rel % 2),
            rel % 4,
        )
    };
    TrackText {
        artist: unbound_artist_name(artist_id),
        album: Some(unbound_album_name(album_id)),
        title: unbound_song_title(song, within_artist),
    }
}

/// A play of track `pick` of `tracks` at `at_s`, or of an unbound track
/// when `pick` is past the end (`pick - tracks.len()` selects the unbound song).
fn record(tracks: &[(String, String, String)], pick: usize, at_s: i64, n: usize) -> ImportRecord {
    let track = match tracks.get(pick) {
        Some((artist, album, title)) => TrackText {
            artist: artist.clone(),
            album: Some(album.clone()),
            title: title.clone(),
        },
        None => unbound_track(pick - tracks.len()),
    };
    let mut key = b"size".to_vec();
    key.extend_from_slice(&at_s.to_be_bytes());
    key.extend_from_slice(&(n as u64).to_be_bytes());
    ImportRecord {
        source_key: key,
        played_at_ms: at_s * 1000,
        track,
        ids: Identifiers::default(),
        payload_json: format!("{{\"n\":{n}}}"),
    }
}

/// A random number generator that needs no crate: the same seed, the same
/// history.
struct Mix(u64);

impl Mix {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

/// Imports `plays` invented plays, from 2008 to the library's present, grouped
/// into realistic listening sessions (ordinary 3–25 play sessions, occasional
/// 120–300 play sessions, and two 1,200-play marathon sessions at full size).
/// Three quarters are of music the library does not have (with a long tail of
/// songs played once or twice); the rest draw from the library, leaning on a
/// few favourites.
fn import(library: &LibraryStore, account: Id, plays: usize) -> std::time::Duration {
    let tracks = tracks(library);
    let mut mix = Mix(7);
    let start_s = 1_199_145_600; // 2008-01-01
    let end_s = NOW / 1000 - 86_400;

    // Partition `plays` into sessions with realistic lengths.
    let mut sessions: Vec<usize> = Vec::new();
    let mut remaining = plays;
    let mut marathon_placed = 0usize;
    while remaining > 0 {
        let len = if plays >= 10_000
            && ((marathon_placed == 0 && remaining <= (plays * 2) / 3)
                || (marathon_placed == 1 && remaining <= plays / 20))
            && remaining >= 1_200
        {
            marathon_placed += 1;
            1_200
        } else if plays >= 10_000 && mix.next().is_multiple_of(80) && remaining >= 120 {
            (120 + usize::try_from(mix.next() % 181).unwrap()).min(remaining)
        } else {
            (3 + usize::try_from(mix.next() % 23).unwrap()).min(remaining)
        };
        sessions.push(len);
        remaining -= len;
    }

    // Assign within-session spacing (3–5 min) and distribute inter-session gaps
    // evenly across `start_s..end_s` so every month from 2008 to 2026 has plays
    // and consecutive sessions are always separated by > 1 hour.
    let mut intra_steps: Vec<i64> = Vec::with_capacity(plays);
    let mut total_intra_s: i64 = 0;
    for &len in &sessions {
        for j in 0..len {
            let step = if j == 0 {
                0
            } else {
                180 + i64::try_from(mix.next() % 121).unwrap()
            };
            intra_steps.push(step);
            total_intra_s += step;
        }
    }
    let gap_count = i64::try_from(sessions.len().saturating_sub(1))
        .unwrap()
        .max(1);
    let inter_gap_s = ((end_s - start_s - total_intra_s) / gap_count).max(3_600);

    let began = Instant::now();
    let mut batch = Vec::new();
    let mut cur_s = start_s;
    let mut n = 0usize;
    let mut tail_n = 0usize;
    for (s_idx, &len) in sessions.iter().enumerate() {
        if s_idx > 0 {
            cur_s += inter_gap_s;
        }
        for j in 0..len {
            if j > 0 {
                cur_s += intra_steps[n];
            }
            let roll = mix.next();
            let pick = if !roll.is_multiple_of(4) {
                let tier = mix.next() % 100;
                let unbound_idx = if tier < 25 {
                    let x = (mix.next() % 10_000) as f64 / 10_000.0;
                    (x * x * UNBOUND_TOP_SONGS as f64) as usize
                } else if tier < 78 {
                    let offset = if mix.next().is_multiple_of(2) {
                        let x = (mix.next() % 10_000) as f64 / 10_000.0;
                        (x * x * UNBOUND_MID_SONGS as f64) as usize
                    } else {
                        usize::try_from(mix.next() % UNBOUND_MID_SONGS as u64).unwrap()
                    };
                    UNBOUND_TOP_SONGS + offset
                } else {
                    let offset = tail_n % UNBOUND_TAIL_SONGS;
                    tail_n += 1;
                    UNBOUND_TOP_SONGS + UNBOUND_MID_SONGS + offset
                };
                tracks.len() + unbound_idx
            } else if mix.next() % 100 < 65 {
                // Squared, so the low end of the library is played most.
                let x = (mix.next() % 10_000) as f64 / 10_000.0;
                (x * x * tracks.len() as f64) as usize
            } else {
                usize::try_from(mix.next() % tracks.len() as u64).unwrap()
            };
            batch.push(record(&tracks, pick, cur_s, n));
            n += 1;
            if batch.len() == 5_000 || n == plays {
                let from = batch.first().unwrap().played_at_ms;
                let to = batch.last().unwrap().played_at_ms + 1000;
                let records = std::mem::take(&mut batch);
                let stored = library
                    .history()
                    .ingest(Observations::Imports {
                        account,
                        batch: &Batch {
                            records,
                            span: Span {
                                from_ms: from,
                                to_ms: to,
                            },
                            cursor: format!("{{\"readBefore\":{}}}", to / 1000),
                        },
                        full: false,
                    })
                    .unwrap();
                assert!(matches!(stored, IngestOutcome::Imports(_)));
            }
        }
    }
    began.elapsed()
}

fn zone(library: &LibraryStore, listener: Id) {
    library
        .history()
        .set_zone_periods(
            WriteRequest {
                method: "history.setTimeZones",
                command: None,
                client: None,
            },
            listener,
            None,
            vec![ZonePeriodRow {
                zone_name: "America/New_York".to_owned(),
                from_ms: None,
                to_ms: None,
            }],
            |_| String::new(),
        )
        .unwrap();
}

/// The artist with the most counted plays.
fn favourite(library: &LibraryStore) -> Id {
    library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT a.public_uuid FROM play_event pe
                 JOIN recording r ON r.id = pe.recording_id
                 JOIN artist_credit_name acn ON acn.artist_credit_id = r.display_artist_credit_id
                 JOIN artist a ON a.id = acn.artist_id
                 GROUP BY a.id ORDER BY count(*) DESC LIMIT 1",
                [],
                |row| Ok(Id::from_bytes(row.get(0)?)),
            )?)
        })
        .unwrap()
}

/// The slowest of `times` runs of `work`, after one to warm the cache.
fn slowest(times: usize, mut work: impl FnMut()) -> std::time::Duration {
    work();
    (0..times)
        .map(|_| {
            let began = Instant::now();
            work();
            began.elapsed()
        })
        .max()
        .unwrap_or_default()
}

#[test]
fn the_counts_and_an_artists_years_agree_with_counting_by_hand() {
    let invented = library(30);
    let store = &invented.store;
    let account = store
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let listener = store.history().default_listener().unwrap().unwrap();
    zone(store, listener);
    import(store, account, 3_000);
    let counts = store.play_counts(listener).unwrap();
    let total: i64 = counts.iter().map(|(_, plays, _)| plays).sum();
    let by_hand: i64 = store
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT count(*) FROM play_event WHERE recording_id IS NOT NULL AND counts = 1",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(total, by_hand);
    assert!(
        total > 600,
        "roughly a quarter of the plays are of the library: {total}"
    );
    let artist = favourite(store);
    let years = store.artist_plays_by_year(listener, artist).unwrap();
    assert!(years.windows(2).all(|pair| pair[0].0 < pair[1].0));
    assert!(years.first().unwrap().0 >= 2007 && years.last().unwrap().0 <= 2026);
    let of_artist: i64 = store
        .read(move |connection| {
            Ok(connection.query_row(
                "SELECT count(*) FROM play_event pe
                 JOIN recording r ON r.id = pe.recording_id
                 JOIN artist_credit_name acn ON acn.artist_credit_id = r.display_artist_credit_id
                 WHERE acn.artist_id = (SELECT id FROM artist WHERE public_uuid = ?1)
                   AND pe.counts = 1",
                [artist.as_bytes()],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(years.iter().map(|(_, plays)| plays).sum::<i64>(), of_artist);
}

#[test]
#[ignore = "slow: 250,000 plays; run it by name with --ignored"]
fn imported_size() {
    const PLAYS: usize = 250_000;
    let began = Instant::now();
    let invented = library(860);
    let store = &invented.store;
    eprintln!(
        "invented {} tracks of {} artists in {:?}",
        invented.invented.tracks,
        invented.invented.artists,
        began.elapsed()
    );
    let account = store
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let listener = store.history().default_listener().unwrap().unwrap();
    zone(store, listener);
    let took = import(store, account, PLAYS - 2_650);
    // Seed 2,500 Spotify-style `stream_import` plays across 600 distinct
    // `spotify_track` items via real ingestion (`apply_streams`) so
    // `history.search` exercises real `spotify_track` items as well.
    let spotify_streams: Vec<ritornel_contract::SpotifyStream> = (0..2_500usize)
        .map(|i| {
            let track_idx = i % 600;
            let artist_idx = 9_650 + (track_idx / 4);
            let album_idx = 19_500 + (track_idx / 2);
            let start_s = 1_514_764_800 + (i as i64) * 100_000 + 37; // 2018..2026
            let played_ms = 195_000;
            ritornel_contract::SpotifyStream {
                ended_at_ms: start_s * 1000 + played_ms,
                played_ms,
                track_uri: format!("spotify:track:bench{track_idx:05}"),
                title: format!(
                    "Stream {}",
                    unbound_song_title(40_000 + track_idx, track_idx % 4)
                ),
                artist: unbound_artist_name(artist_idx),
                album: Some(unbound_album_name(album_idx)),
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
        })
        .collect();
    store
        .history()
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            Id::from_bytes([0x59; 16]),
            spotify_streams,
            "bench".to_owned(),
        )
        .unwrap();
    // Seed 150 itemless unbound observations (`source_item_id IS NULL`) with
    // derived counted plays so `history.search` exercises itemless observations.
    store
        .write(
            WriteRequest {
                method: "test.seed_itemless_obs",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            |write| {
                let rev = write.rev();
                let conn = write.connection();
                let listener_row: i64 =
                    conn.query_row("SELECT id FROM listener LIMIT 1", [], |r| r.get(0))?;
                let endpoint_id: i64 = conn.query_row(
                    "SELECT id FROM history_endpoint WHERE kind = 'import' LIMIT 1",
                    [],
                    |r| r.get(0),
                )?;
                let mut ha_ids: Vec<(i64, String)> = Vec::new();
                {
                    let mut stmt = conn.prepare(
                        "SELECT id, name FROM heard_artist
                         WHERE artist_id IS NULL AND library_artist_id IS NULL
                         ORDER BY id DESC LIMIT 30",
                    )?;
                    let mut rows = stmt.query([])?;
                    while let Some(row) = rows.next()? {
                        ha_ids.push((row.get(0)?, row.get(1)?));
                    }
                }
                for i in 0..150usize {
                    let (ha_id, artist_name) = &ha_ids[i % ha_ids.len()];
                    let title = format!(
                        "Itemless {}",
                        SHARED_SONG_TITLES[i % SHARED_SONG_TITLES.len()]
                    );
                    let at_ms = 1_736_000_000_000 + (i as i64) * 3_600_000; // 2025
                    let ymd = 20250104 + i64::try_from(i / 24).unwrap_or(0);
                    let rec_json = serde_json::json!({
                        "artist": artist_name,
                        "title": title,
                    })
                    .to_string();
                    let ext_key = format!("bench_itemless_{i}");
                    conn.execute(
                        "INSERT INTO history_observation (
                           public_uuid, endpoint_id, external_key, kind, source_item_id,
                           listener_id, captured_at_ms, received_at_ms, zone_basis,
                           played_at_ms, ingested_at_revision, record_version, record, rev
                         ) VALUES (
                           randomblob(16), ?1, ?2, 'stream_import', NULL, ?3, ?4, ?4,
                           'none', ?4, ?5, 1, ?6, ?5
                         )",
                        (
                            endpoint_id,
                            ext_key.as_bytes(),
                            listener_row,
                            at_ms,
                            rev,
                            rec_json,
                        ),
                    )?;
                    let obs_id = conn.last_insert_rowid();
                    conn.execute(
                        "INSERT INTO play_event (
                           public_uuid, listener_id, source_item_id,
                           event_at_ms, time_anchor, clock_basis,
                           zone_name, zone_basis, utc_offset_minutes,
                           local_date_ymd, month_day, local_hour, local_dow, calendar_basis,
                           evidence_class, outcome, counts, count_basis,
                           play_rule_version, grouper_version, excluded, is_ours, rev
                         ) VALUES (
                           randomblob(16), ?1, NULL, ?2, 'start', 'source_utc',
                           'America/New_York', 'assumed', -300, ?3, ?4, 14, 5, 'zone',
                           'observed', 'listened', 1, 'source_verdict',
                           2, 7, 0, 0, ?5
                         )",
                        (listener_row, at_ms, ymd, ymd % 10_000, rev),
                    )?;
                    let pe_id = conn.last_insert_rowid();
                    conn.execute(
                        "INSERT INTO play_event_observation (
                           play_event_id, observation_id, role, rev
                         ) VALUES (?1, ?2, 'primary', ?3)",
                        (pe_id, obs_id, rev),
                    )?;
                    conn.execute(
                        "INSERT INTO play_event_artist (
                           play_event_id, heard_artist_id, listener_id, counted,
                           local_date_ymd, event_at_ms, rev
                         ) VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6)",
                        (pe_id, ha_id, listener_row, ymd, at_ms, rev),
                    )?;
                }
                Ok(String::new())
            },
        )
        .unwrap();
    eprintln!(
        "imported {PLAYS} plays (incl. 2,500 Spotify streams + 150 itemless obs) in {took:?}"
    );

    let counts = store.play_counts(listener).unwrap();
    let songs = slowest(5, || {
        assert_eq!(store.play_counts(listener).unwrap().len(), counts.len());
    });
    let artist = favourite(store);
    let years = slowest(5, || {
        assert!(
            !store
                .artist_plays_by_year(listener, artist)
                .unwrap()
                .is_empty()
        );
    });
    // What an artist's page and an album's read: the sentence, the years
    // and, for the artist, the records played most.
    let today = Today {
        now_ms: NOW,
        year: 2026,
        month: 11,
        date: 20261115,
    };
    let page = store
        .artist_history(listener, artist, today)
        .unwrap()
        .unwrap();
    let artist_page = slowest(5, || {
        store
            .artist_history(listener, artist, today)
            .unwrap()
            .unwrap();
    });
    let album = page.records.first().unwrap().tile.album;
    let album_page = slowest(5, || {
        store
            .history()
            .album_history(listener, album, today)
            .unwrap()
            .unwrap();
    });
    // What Lean back reads for a song of the record played most: its facts,
    // with every play's hour of the listener's to hold the record's against.
    let song = store.album_page(album).unwrap().unwrap().tracks[0].track_id;
    let lean_back = slowest(5, || {
        store
            .history()
            .track_history(listener, song.into(), today)
            .unwrap()
            .unwrap();
    });
    // What the History tab reads: every counted play, by day and artist.
    let stream = slowest(3, || {
        assert!(
            store
                .history()
                .history_stream(listener, today)
                .unwrap()
                .months
                > 200
        );
    });
    let report = slowest(1, || {
        store.history().import_report(account, 50).unwrap();
    });
    // What History's lists read: every artist and every album heard.
    let heard = ritornel_contract::HeardListParams::default();
    let artists = slowest(5, || {
        assert!(
            store
                .history()
                .heard_artists(listener, heard.clone(), today)
                .unwrap()
                .total
                > 0
        );
    });
    let albums = slowest(5, || {
        assert!(
            store
                .history()
                .heard_albums(listener, heard.clone(), today)
                .unwrap()
                .total
                > 0
        );
    });
    // Period and time-of-week reads at 250,000 plays, with latency bounds.
    let month_params = ritornel_contract::HeardListParams {
        scope: Some(ritornel_contract::HistoryScope {
            from_date: Some("2026-08-01".into()),
            to_date: Some("2026-08-31".into()),
            ..ritornel_contract::HistoryScope::default()
        }),
        ..ritornel_contract::HeardListParams::default()
    };
    let month_artists = slowest(5, || {
        assert!(
            store
                .history()
                .heard_artists(listener, month_params.clone(), today)
                .unwrap()
                .total
                > 0
        );
    });
    let month_albums = slowest(5, || {
        assert!(
            store
                .history()
                .heard_albums(listener, month_params.clone(), today)
                .unwrap()
                .total
                > 0
        );
    });
    let year_params = ritornel_contract::HeardListParams {
        scope: Some(ritornel_contract::HistoryScope {
            from_date: Some("2025-01-01".into()),
            to_date: Some("2025-12-31".into()),
            ..ritornel_contract::HistoryScope::default()
        }),
        ..ritornel_contract::HeardListParams::default()
    };
    let year_artists = slowest(5, || {
        assert!(
            store
                .history()
                .heard_artists(listener, year_params.clone(), today)
                .unwrap()
                .total
                > 0
        );
    });
    let year_songs = slowest(5, || {
        assert!(
            store
                .history()
                .heard_songs(listener, year_params.clone(), today)
                .unwrap()
                .total
                > 0
        );
    });
    let read_lifetime_songs = || {
        assert!(
            store
                .history()
                .heard_songs(listener, heard.clone(), today)
                .unwrap()
                .total
                > 0
        );
    };
    let began_first_lifetime_songs = Instant::now();
    read_lifetime_songs();
    let first_lifetime_songs = began_first_lifetime_songs.elapsed();
    let lifetime_songs = slowest(3, read_lifetime_songs);
    // Desktop All-time overview: five reads (stream, month span, top 6
    // artists/albums/songs) measured alone and concurrently on the store.
    let top6 = ritornel_contract::HeardListParams {
        limit: Some(6),
        ..ritornel_contract::HeardListParams::default()
    };
    let month_span_params = ritornel_contract::HistorySpanParams {
        scope: None,
        by: ritornel_contract::SpanGranularity::Month,
        top: None,
        layers: None,
    };
    let month_span_cohorts_params = ritornel_contract::HistorySpanParams {
        scope: None,
        by: ritornel_contract::SpanGranularity::Month,
        top: None,
        layers: Some(ritornel_contract::SpanLayers::ArtistFirstPlayedYear),
    };
    let all_time_span_month = slowest(3, || {
        assert!(
            store
                .history()
                .history_span(listener, month_span_params.clone(), today)
                .unwrap()
                .buckets
                .len()
                > 200
        );
    });
    let all_time_span_month_cohorts = slowest(3, || {
        let res = store
            .history()
            .history_span(listener, month_span_cohorts_params.clone(), today)
            .unwrap();
        assert!(res.buckets.len() > 200);
        assert!(!res.series.is_empty());
    });
    let mut distinct_artists = 0u64;
    let all_time_artists_6 = slowest(3, || {
        distinct_artists = store
            .history()
            .heard_artists(listener, top6.clone(), today)
            .unwrap()
            .total;
        assert!(distinct_artists > 0);
    });
    let mut distinct_albums = 0u64;
    let all_time_albums_6 = slowest(3, || {
        distinct_albums = store
            .history()
            .heard_albums(listener, top6.clone(), today)
            .unwrap()
            .total;
        assert!(distinct_albums > 0);
    });
    let mut distinct_songs = 0u64;
    let all_time_songs_6 = slowest(3, || {
        distinct_songs = store
            .history()
            .heard_songs(listener, top6.clone(), today)
            .unwrap()
            .total;
        assert!(distinct_songs > 0);
    });
    let five_parallel = slowest(3, || {
        std::thread::scope(|s| {
            let t1 = s.spawn(|| {
                store
                    .history()
                    .history_stream(listener, today)
                    .unwrap()
                    .months
            });
            let t2 = s.spawn(|| {
                store
                    .history()
                    .history_span(listener, month_span_params.clone(), today)
                    .unwrap()
                    .plays
            });
            let t3 = s.spawn(|| {
                store
                    .history()
                    .heard_artists(listener, top6.clone(), today)
                    .unwrap()
                    .total
            });
            let t4 = s.spawn(|| {
                store
                    .history()
                    .heard_albums(listener, top6.clone(), today)
                    .unwrap()
                    .total
            });
            let t5 = s.spawn(|| {
                store
                    .history()
                    .heard_songs(listener, top6.clone(), today)
                    .unwrap()
                    .total
            });
            assert!(t1.join().unwrap() > 200);
            assert!(t2.join().unwrap() > 0);
            assert!(t3.join().unwrap() > 0);
            assert!(t4.join().unwrap() > 0);
            assert!(t5.join().unwrap() > 0);
        });
    });
    let album_songs_params = ritornel_contract::HeardListParams {
        scope: Some(ritornel_contract::HistoryScope {
            subject: Some(ritornel_contract::HistorySubject::Album {
                album: Some(album),
                artist_key: None,
                key: None,
            }),
            ..ritornel_contract::HistoryScope::default()
        }),
        ..ritornel_contract::HeardListParams::default()
    };
    let album_songs = slowest(5, || {
        assert!(
            store
                .history()
                .heard_songs(listener, album_songs_params.clone(), today)
                .unwrap()
                .total
                > 0
        );
    });
    let top_song = store
        .history()
        .heard_songs(listener, album_songs_params.clone(), today)
        .unwrap()
        .songs
        .into_iter()
        .next()
        .unwrap();
    let song_albums_params = ritornel_contract::HeardListParams {
        scope: Some(ritornel_contract::HistoryScope {
            subject: Some(top_song.subject),
            ..ritornel_contract::HistoryScope::default()
        }),
        ..ritornel_contract::HeardListParams::default()
    };
    let song_albums = slowest(5, || {
        assert!(
            store
                .history()
                .heard_albums(listener, song_albums_params.clone(), today)
                .unwrap()
                .total
                > 0
        );
    });
    let weekend_params = ritornel_contract::HeardListParams {
        scope: Some(ritornel_contract::HistoryScope {
            time_of_week: Some(ritornel_contract::TimeOfWeek {
                weekdays: Some(vec![
                    ritornel_contract::Weekday::Saturday,
                    ritornel_contract::Weekday::Sunday,
                ]),
                from_hour: None,
                to_hour: None,
            }),
            ..ritornel_contract::HistoryScope::default()
        }),
        ..ritornel_contract::HeardListParams::default()
    };
    let lifetime_weekend_artists = slowest(3, || {
        assert!(
            store
                .history()
                .heard_artists(listener, weekend_params.clone(), today)
                .unwrap()
                .total
                > 0
        );
    });
    let lifetime_days_span = slowest(5, || {
        assert!(
            store
                .history()
                .history_span(
                    listener,
                    ritornel_contract::HistorySpanParams {
                        scope: None,
                        by: ritornel_contract::SpanGranularity::Month,
                        top: None,
                        layers: None,
                    },
                    today,
                )
                .unwrap()
                .days
                > 1000
        );
    });
    let recent_one = store.history().recent_plays(listener, 1, None).unwrap();
    let around_id = recent_one[0].play_id;
    let around_plays = slowest(5, || {
        assert_eq!(
            store
                .history()
                .history_plays(
                    listener,
                    ritornel_contract::HistoryPlaysParams {
                        around_play_id: Some(around_id.into()),
                        limit: Some(30),
                        ..ritornel_contract::HistoryPlaysParams::default()
                    },
                    today,
                )
                .unwrap()
                .plays
                .len(),
            30
        );
    });
    let plays_page_500 = slowest(5, || {
        assert_eq!(
            store
                .history()
                .history_plays(
                    listener,
                    ritornel_contract::HistoryPlaysParams {
                        limit: Some(500),
                        ..ritornel_contract::HistoryPlaysParams::default()
                    },
                    today,
                )
                .unwrap()
                .plays
                .len(),
            500
        );
    });
    let mut open_play_id = None;
    let artist_sessions = slowest(5, || {
        let res = store
            .history()
            .history_sessions(
                listener,
                ritornel_contract::HistorySessionsParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        subject: Some(ritornel_contract::HistorySubject::artist_id(artist.into())),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    limit: Some(20),
                    ..ritornel_contract::HistorySessionsParams::default()
                },
                today,
            )
            .unwrap();
        assert!(!res.sessions.is_empty());
        assert!(
            res.sessions.iter().any(|s| s.play_count.unwrap_or(0) > 1),
            "expected multi-play sessions in 250k fixture"
        );
        if open_play_id.is_none() {
            open_play_id = res
                .sessions
                .iter()
                .max_by_key(|s| s.play_count.unwrap_or(0))
                .and_then(|s| s.plays.first())
                .map(|p| p.play.play.play_id);
        }
    });
    let open_play_id = open_play_id.unwrap();
    let mut open_edge_ids = None;
    let open_session_with_subject = slowest(5, || {
        let res = store
            .history()
            .history_session(
                listener,
                ritornel_contract::HistorySessionParams {
                    play_id: Some(open_play_id.into()),
                    subject: Some(ritornel_contract::HistorySubject::artist_id(artist.into())),
                    before_play_id: None,
                    after_play_id: None,
                    until_play_id: None,
                    limit: Some(500),
                },
                today,
            )
            .unwrap();
        assert!(!res.plays.is_empty());
        if open_edge_ids.is_none() && res.plays.len() >= 4 {
            open_edge_ids = Some((
                res.plays.first().unwrap().play.play.play_id,
                res.plays.last().unwrap().play.play.play_id,
                res.plays.len(),
            ));
        }
    });
    let (gap_left, gap_right, gap_span_len) =
        open_edge_ids.expect("multi-play session should have at least 4 plays");
    let session_middle_gap_after = slowest(5, || {
        let res = store
            .history()
            .history_session(
                listener,
                ritornel_contract::HistorySessionParams {
                    play_id: None,
                    subject: Some(ritornel_contract::HistorySubject::artist_id(artist.into())),
                    before_play_id: None,
                    after_play_id: Some(gap_left.into()),
                    until_play_id: Some(gap_right.into()),
                    limit: Some(50),
                },
                today,
            )
            .unwrap();
        assert!(!res.plays.is_empty());
        assert_eq!(res.omitted_before, Some(0));
        assert_eq!(
            res.omitted_after,
            Some((gap_span_len - 2).saturating_sub(res.plays.len()) as u64)
        );
    });
    let session_middle_gap_before = slowest(5, || {
        let res = store
            .history()
            .history_session(
                listener,
                ritornel_contract::HistorySessionParams {
                    play_id: None,
                    subject: Some(ritornel_contract::HistorySubject::artist_id(artist.into())),
                    before_play_id: Some(gap_right.into()),
                    after_play_id: None,
                    until_play_id: Some(gap_left.into()),
                    limit: Some(50),
                },
                today,
            )
            .unwrap();
        assert!(!res.plays.is_empty());
        assert_eq!(res.omitted_after, Some(0));
        assert_eq!(
            res.omitted_before,
            Some((gap_span_len - 2).saturating_sub(res.plays.len()) as u64)
        );
    });
    let rare_rec = counts
        .iter()
        .find(|(_, plays, _)| *plays <= 3)
        .or_else(|| counts.last())
        .unwrap()
        .0;
    let rare_song_sessions = slowest(5, || {
        let res = store
            .history()
            .history_sessions(
                listener,
                ritornel_contract::HistorySessionsParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        subject: Some(ritornel_contract::HistorySubject::song_recording(
                            rare_rec.into(),
                        )),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    limit: Some(20),
                    ..ritornel_contract::HistorySessionsParams::default()
                },
                today,
            )
            .unwrap();
        assert!(!res.sessions.is_empty());
    });
    let all_music_sessions = slowest(5, || {
        let res = store
            .history()
            .history_sessions(
                listener,
                ritornel_contract::HistorySessionsParams {
                    scope: None,
                    limit: Some(20),
                    ..ritornel_contract::HistorySessionsParams::default()
                },
                today,
            )
            .unwrap();
        assert!(!res.sessions.is_empty());
        assert!(res.sessions.iter().all(|s| s.matched_count.is_none()));
    });
    // Day-view scrolling: busiest-day landing + `before` / `after` cursor pages
    // (limit 20) for all music and for heavy bound / unbound artists.
    let busiest_day_ymd: i64 = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT local_date_ymd FROM play_event
                 WHERE listener_id = (SELECT id FROM listener WHERE public_uuid = ?1)
                   AND local_date_ymd IS NOT NULL
                 GROUP BY local_date_ymd ORDER BY count(*) DESC, local_date_ymd DESC LIMIT 1",
                [listener.as_bytes()],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    let busiest_day_str = format!(
        "{:04}-{:02}-{:02}",
        busiest_day_ymd / 10_000,
        (busiest_day_ymd / 100) % 100,
        busiest_day_ymd % 100
    );
    let mut day_older_cursor = None;
    let mut day_shape = (0usize, 0usize);
    let all_music_sessions_day = slowest(5, || {
        let res = store
            .history()
            .history_sessions(
                listener,
                ritornel_contract::HistorySessionsParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        from_date: Some(busiest_day_str.clone()),
                        to_date: Some(busiest_day_str.clone()),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    limit: Some(20),
                    ..ritornel_contract::HistorySessionsParams::default()
                },
                today,
            )
            .unwrap();
        assert!(!res.sessions.is_empty());
        day_shape = (
            res.sessions.len(),
            res.sessions.iter().map(|s| s.plays.len()).sum(),
        );
        if day_older_cursor.is_none() {
            day_older_cursor = res.older;
        }
    });
    let to_wire_cursor = |c: ritornel_history::PlayCursor| ritornel_contract::PlayCursor {
        played_at_ms: c.at_ms,
        play_id: c.play_id.into(),
    };
    let day_older_cursor =
        to_wire_cursor(day_older_cursor.expect("busiest day must emit an older cursor"));
    let mut older_newer_cursor = None;
    let mut before_shape = (0usize, 0usize);
    let all_music_sessions_before = slowest(5, || {
        let res = store
            .history()
            .history_sessions(
                listener,
                ritornel_contract::HistorySessionsParams {
                    scope: None,
                    before: Some(day_older_cursor),
                    limit: Some(20),
                    ..ritornel_contract::HistorySessionsParams::default()
                },
                today,
            )
            .unwrap();
        assert!(!res.sessions.is_empty());
        before_shape = (
            res.sessions.len(),
            res.sessions.iter().map(|s| s.plays.len()).sum(),
        );
        if older_newer_cursor.is_none() {
            older_newer_cursor = res.newer;
        }
    });
    let older_newer_cursor =
        to_wire_cursor(older_newer_cursor.expect("older cursor page must emit a newer cursor"));
    let mut after_shape = (0usize, 0usize);
    let all_music_sessions_after = slowest(5, || {
        let res = store
            .history()
            .history_sessions(
                listener,
                ritornel_contract::HistorySessionsParams {
                    scope: None,
                    after: Some(older_newer_cursor),
                    limit: Some(20),
                    ..ritornel_contract::HistorySessionsParams::default()
                },
                today,
            )
            .unwrap();
        assert!(!res.sessions.is_empty());
        after_shape = (
            res.sessions.len(),
            res.sessions.iter().map(|s| s.plays.len()).sum(),
        );
    });
    let artist_first_page = store
        .history()
        .history_sessions(
            listener,
            ritornel_contract::HistorySessionsParams {
                scope: Some(ritornel_contract::HistoryScope {
                    subject: Some(ritornel_contract::HistorySubject::artist_id(artist.into())),
                    ..ritornel_contract::HistoryScope::default()
                }),
                limit: Some(20),
                ..ritornel_contract::HistorySessionsParams::default()
            },
            today,
        )
        .unwrap();
    let artist_older_cursor = to_wire_cursor(
        artist_first_page
            .older
            .expect("heavy artist first page must emit older cursor"),
    );
    let mut artist_newer_cursor = None;
    let subject_sessions_before = slowest(5, || {
        let res = store
            .history()
            .history_sessions(
                listener,
                ritornel_contract::HistorySessionsParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        subject: Some(ritornel_contract::HistorySubject::artist_id(artist.into())),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    before: Some(artist_older_cursor),
                    limit: Some(20),
                    ..ritornel_contract::HistorySessionsParams::default()
                },
                today,
            )
            .unwrap();
        assert!(!res.sessions.is_empty());
        if artist_newer_cursor.is_none() {
            artist_newer_cursor = res.newer;
        }
    });
    let artist_newer_cursor = to_wire_cursor(
        artist_newer_cursor.expect("heavy artist older page must emit newer cursor"),
    );
    let subject_sessions_after = slowest(5, || {
        let res = store
            .history()
            .history_sessions(
                listener,
                ritornel_contract::HistorySessionsParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        subject: Some(ritornel_contract::HistorySubject::artist_id(artist.into())),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    after: Some(artist_newer_cursor),
                    limit: Some(20),
                    ..ritornel_contract::HistorySessionsParams::default()
                },
                today,
            )
            .unwrap();
        assert!(!res.sessions.is_empty());
    });
    // Heavy unbound (streamed-only) artist & song from the 250k fixture.
    let heavy_unbound_artist = store
        .history()
        .heard_artists(
            listener,
            ritornel_contract::HeardListParams {
                limit: Some(100),
                ..ritornel_contract::HeardListParams::default()
            },
            today,
        )
        .unwrap()
        .artists
        .into_iter()
        .find(|a| a.artist_id.is_none())
        .expect("at least one heavy unbound artist in fixture");
    let heavy_unbound_plays_count = heavy_unbound_artist.heard.plays;
    let heavy_unbound_subj = heavy_unbound_artist
        .subject
        .expect("heavy unbound artist subject");
    let heavy_unbound_song_subj = store
        .history()
        .heard_songs(
            listener,
            ritornel_contract::HeardListParams {
                scope: Some(ritornel_contract::HistoryScope {
                    subject: Some(heavy_unbound_subj.clone()),
                    ..ritornel_contract::HistoryScope::default()
                }),
                limit: Some(1),
                ..ritornel_contract::HeardListParams::default()
            },
            today,
        )
        .unwrap()
        .songs
        .into_iter()
        .next()
        .expect("top song for heavy unbound artist")
        .subject;
    let unbound_artist_plays = slowest(5, || {
        let res = store
            .history()
            .history_plays(
                listener,
                ritornel_contract::HistoryPlaysParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        subject: Some(heavy_unbound_subj.clone()),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    limit: Some(50),
                    ..ritornel_contract::HistoryPlaysParams::default()
                },
                today,
            )
            .unwrap();
        assert!(!res.plays.is_empty());
    });
    let unbound_artist_sessions = slowest(5, || {
        let res = store
            .history()
            .history_sessions(
                listener,
                ritornel_contract::HistorySessionsParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        subject: Some(heavy_unbound_subj.clone()),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    limit: Some(20),
                    ..ritornel_contract::HistorySessionsParams::default()
                },
                today,
            )
            .unwrap();
        assert!(!res.sessions.is_empty());
    });
    let unbound_first_page = store
        .history()
        .history_sessions(
            listener,
            ritornel_contract::HistorySessionsParams {
                scope: Some(ritornel_contract::HistoryScope {
                    subject: Some(heavy_unbound_subj.clone()),
                    ..ritornel_contract::HistoryScope::default()
                }),
                limit: Some(20),
                ..ritornel_contract::HistorySessionsParams::default()
            },
            today,
        )
        .unwrap();
    let unbound_older_cursor = to_wire_cursor(
        unbound_first_page
            .older
            .expect("heavy unbound artist first page must emit older cursor"),
    );
    let mut unbound_newer_cursor = None;
    let unbound_subject_sessions_before = slowest(5, || {
        let res = store
            .history()
            .history_sessions(
                listener,
                ritornel_contract::HistorySessionsParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        subject: Some(heavy_unbound_subj.clone()),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    before: Some(unbound_older_cursor),
                    limit: Some(20),
                    ..ritornel_contract::HistorySessionsParams::default()
                },
                today,
            )
            .unwrap();
        assert!(!res.sessions.is_empty());
        if unbound_newer_cursor.is_none() {
            unbound_newer_cursor = res.newer;
        }
    });
    let unbound_newer_cursor = to_wire_cursor(
        unbound_newer_cursor.expect("heavy unbound artist older page must emit newer cursor"),
    );
    let unbound_subject_sessions_after = slowest(5, || {
        let res = store
            .history()
            .history_sessions(
                listener,
                ritornel_contract::HistorySessionsParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        subject: Some(heavy_unbound_subj.clone()),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    after: Some(unbound_newer_cursor),
                    limit: Some(20),
                    ..ritornel_contract::HistorySessionsParams::default()
                },
                today,
            )
            .unwrap();
        assert!(!res.sessions.is_empty());
    });
    let unbound_artist_span_songs = slowest(5, || {
        let res = store
            .history()
            .history_span(
                listener,
                ritornel_contract::HistorySpanParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        subject: Some(heavy_unbound_subj.clone()),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    by: ritornel_contract::SpanGranularity::Year,
                    top: Some(ritornel_contract::SpanTopParams {
                        kind: ritornel_contract::SpanTopKind::Songs,
                        limit: Some(3),
                    }),
                    layers: None,
                },
                today,
            )
            .unwrap();
        assert_eq!(res.plays, heavy_unbound_plays_count);
    });
    let unbound_song_plays = slowest(5, || {
        let res = store
            .history()
            .history_plays(
                listener,
                ritornel_contract::HistoryPlaysParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        subject: Some(heavy_unbound_song_subj.clone()),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    limit: Some(50),
                    ..ritornel_contract::HistoryPlaysParams::default()
                },
                today,
            )
            .unwrap();
        assert!(!res.plays.is_empty());
    });
    let lifetime_hours_span = slowest(5, || {
        assert!(
            store
                .history()
                .history_span(
                    listener,
                    ritornel_contract::HistorySpanParams {
                        scope: None,
                        by: ritornel_contract::SpanGranularity::Hour,
                        top: None,
                        layers: None,
                    },
                    today,
                )
                .unwrap()
                .buckets
                .len()
                <= 24
        );
    });
    let span_top_artists_years_all = slowest(3, || {
        let res = store
            .history()
            .history_span(
                listener,
                ritornel_contract::HistorySpanParams {
                    scope: None,
                    by: ritornel_contract::SpanGranularity::Year,
                    top: Some(ritornel_contract::SpanTopParams {
                        kind: ritornel_contract::SpanTopKind::Artists,
                        limit: Some(3),
                    }),
                    layers: None,
                },
                today,
            )
            .unwrap();
        assert!(!res.buckets.is_empty());
        assert!(res.buckets.iter().all(|b| b.top.is_some()));
    });
    let span_top_artists_months_year = slowest(5, || {
        let res = store
            .history()
            .history_span(
                listener,
                ritornel_contract::HistorySpanParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        from_date: Some("2025-01-01".into()),
                        to_date: Some("2025-12-31".into()),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    by: ritornel_contract::SpanGranularity::Month,
                    top: Some(ritornel_contract::SpanTopParams {
                        kind: ritornel_contract::SpanTopKind::Artists,
                        limit: Some(3),
                    }),
                    layers: None,
                },
                today,
            )
            .unwrap();
        assert_eq!(res.buckets.len(), 12);
    });
    let span_top_artists_days_month = slowest(5, || {
        let res = store
            .history()
            .history_span(
                listener,
                ritornel_contract::HistorySpanParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        from_date: Some("2026-08-01".into()),
                        to_date: Some("2026-08-31".into()),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    by: ritornel_contract::SpanGranularity::Day,
                    top: Some(ritornel_contract::SpanTopParams {
                        kind: ritornel_contract::SpanTopKind::Artists,
                        limit: Some(3),
                    }),
                    layers: None,
                },
                today,
            )
            .unwrap();
        assert!(!res.buckets.is_empty());
    });
    let span_top_albums_years_artist = slowest(5, || {
        let res = store
            .history()
            .history_span(
                listener,
                ritornel_contract::HistorySpanParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        subject: Some(ritornel_contract::HistorySubject::artist_id(artist.into())),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    by: ritornel_contract::SpanGranularity::Year,
                    top: Some(ritornel_contract::SpanTopParams {
                        kind: ritornel_contract::SpanTopKind::Albums,
                        limit: Some(3),
                    }),
                    layers: None,
                },
                today,
            )
            .unwrap();
        assert!(!res.buckets.is_empty());
    });
    let span_top_songs_days_artist = slowest(5, || {
        let res = store
            .history()
            .history_span(
                listener,
                ritornel_contract::HistorySpanParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        from_date: Some("2026-08-01".into()),
                        to_date: Some("2026-08-31".into()),
                        subject: Some(ritornel_contract::HistorySubject::artist_id(artist.into())),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    by: ritornel_contract::SpanGranularity::Day,
                    top: Some(ritornel_contract::SpanTopParams {
                        kind: ritornel_contract::SpanTopKind::Songs,
                        limit: Some(3),
                    }),
                    layers: None,
                },
                today,
            )
            .unwrap();
        assert!(res.buckets.iter().all(|b| b.top.is_some()));
    });
    let span_top_artists_hours_all = slowest(3, || {
        let res = store
            .history()
            .history_span(
                listener,
                ritornel_contract::HistorySpanParams {
                    scope: None,
                    by: ritornel_contract::SpanGranularity::Hour,
                    top: Some(ritornel_contract::SpanTopParams {
                        kind: ritornel_contract::SpanTopKind::Artists,
                        limit: Some(3),
                    }),
                    layers: None,
                },
                today,
            )
            .unwrap();
        assert!(!res.buckets.is_empty());
        assert!(res.buckets.iter().all(|b| b.top.is_some()));
    });
    let span_top_songs_hours_all = slowest(3, || {
        let res = store
            .history()
            .history_span(
                listener,
                ritornel_contract::HistorySpanParams {
                    scope: None,
                    by: ritornel_contract::SpanGranularity::Hour,
                    top: Some(ritornel_contract::SpanTopParams {
                        kind: ritornel_contract::SpanTopKind::Songs,
                        limit: Some(3),
                    }),
                    layers: None,
                },
                today,
            )
            .unwrap();
        assert!(!res.buckets.is_empty());
        assert!(res.buckets.iter().all(|b| b.top.is_some()));
    });
    // Worst-case 4,096-step session walk on a second listener in the 250k DB
    // (leaves `listener`'s 250,000 plays untouched).
    let marathon_listener = Id::from_bytes([0x42; 16]);
    store
        .write(
            WriteRequest {
                method: "test.seed_session_walk_bound",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let rev = write.rev();
                let conn = write.connection();
                conn.execute(
                    "INSERT INTO listener (public_uuid, name, rev)
                     VALUES (?1, 'marathon', ?2)",
                    (marathon_listener.as_bytes(), rev),
                )?;
                let lid = conn.last_insert_rowid();
                let base_ms = NOW - 10 * 86_400_000;
                conn.execute(
                    "WITH RECURSIVE seq(n) AS (
                       SELECT 0 UNION ALL SELECT n + 1 FROM seq WHERE n < 4149
                     )
                     INSERT INTO play_event
                       (public_uuid, listener_id, event_at_ms, local_date_ymd, local_hour,
                        local_dow, time_anchor, clock_basis, zone_basis, calendar_basis,
                        evidence_class, outcome, counts, count_basis, play_rule_version,
                        grouper_version, excluded, is_ours, rev)
                     SELECT randomblob(16), ?1, ?2 + n * 120000, 20261105, 0, 4,
                            'start', 'source_utc', 'assumed', 'zone', 'observed',
                            'listened', 1, 'source_verdict', 2, 7, 0, 0, ?3
                     FROM seq",
                    (lid, base_ms, rev),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    let session_walk_bound = slowest(5, || {
        let res = store
            .history()
            .history_plays(
                marathon_listener,
                ritornel_contract::HistoryPlaysParams {
                    limit: Some(50),
                    ..ritornel_contract::HistoryPlaysParams::default()
                },
                today,
            )
            .unwrap();
        assert_eq!(res.plays.len(), 50);
        assert!(
            res.plays
                .iter()
                .all(|p| p.session_start_play_id.is_none() && !p.session_start)
        );
    });
    // Lifetime filters, per-row series, and neighbors.
    let all_time_gone_quiet_artists = slowest(3, || {
        let _ = store
            .history()
            .heard_artists(
                listener,
                ritornel_contract::HeardListParams {
                    limit: Some(50),
                    filter: Some(ritornel_contract::HeardFilter::GoneQuiet),
                    ..ritornel_contract::HeardListParams::default()
                },
                today,
            )
            .unwrap();
    });
    let all_time_gone_quiet_songs = slowest(3, || {
        let _ = store
            .history()
            .heard_songs(
                listener,
                ritornel_contract::HeardListParams {
                    limit: Some(50),
                    filter: Some(ritornel_contract::HeardFilter::GoneQuiet),
                    ..ritornel_contract::HeardListParams::default()
                },
                today,
            )
            .unwrap();
    });
    let year_new_songs = slowest(3, || {
        let _ = store
            .history()
            .heard_songs(
                listener,
                ritornel_contract::HeardListParams {
                    scope: year_params.scope.clone(),
                    limit: Some(50),
                    filter: Some(ritornel_contract::HeardFilter::New),
                    ..ritornel_contract::HeardListParams::default()
                },
                today,
            )
            .unwrap();
    });
    let year_came_back_artists = slowest(3, || {
        let _ = store
            .history()
            .heard_artists(
                listener,
                ritornel_contract::HeardListParams {
                    scope: year_params.scope.clone(),
                    limit: Some(50),
                    filter: Some(ritornel_contract::HeardFilter::CameBack),
                    ..ritornel_contract::HeardListParams::default()
                },
                today,
            )
            .unwrap();
    });
    let ten_year_only_then_songs = slowest(3, || {
        let _ = store
            .history()
            .heard_songs(
                listener,
                ritornel_contract::HeardListParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        from_date: Some("2016-01-01".to_owned()),
                        to_date: Some("2025-12-31".to_owned()),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    limit: Some(50),
                    filter: Some(ritornel_contract::HeardFilter::OnlyThen),
                    ..ritornel_contract::HeardListParams::default()
                },
                today,
            )
            .unwrap();
    });
    let all_time_artists_series_year = slowest(3, || {
        let res = store
            .history()
            .heard_artists(
                listener,
                ritornel_contract::HeardListParams {
                    limit: Some(50),
                    series_by: Some(ritornel_contract::SpanGranularity::Year),
                    ..ritornel_contract::HeardListParams::default()
                },
                today,
            )
            .unwrap();
        assert!(!res.artists.is_empty());
        assert!(res.artists.iter().all(|a| a.heard.series.is_some()));
    });
    let all_time_songs_series_year = slowest(3, || {
        let res = store
            .history()
            .heard_songs(
                listener,
                ritornel_contract::HeardListParams {
                    limit: Some(50),
                    series_by: Some(ritornel_contract::SpanGranularity::Year),
                    ..ritornel_contract::HeardListParams::default()
                },
                today,
            )
            .unwrap();
        assert!(!res.songs.is_empty());
        assert!(res.songs.iter().all(|s| s.heard.series.is_some()));
    });
    let top_bound_song_subj = store
        .history()
        .heard_songs(
            listener,
            ritornel_contract::HeardListParams {
                limit: Some(50),
                ..ritornel_contract::HeardListParams::default()
            },
            today,
        )
        .unwrap()
        .songs
        .into_iter()
        .find(|s| {
            matches!(
                s.subject,
                ritornel_contract::HistorySubject::Song {
                    recording_id: Some(_),
                    ..
                }
            )
        })
        .expect("at least one bound song in fixture")
        .subject;
    let neighbors_bound_next = slowest(5, || {
        let _ = store
            .history()
            .history_neighbors(
                listener,
                ritornel_contract::HistoryNeighborsParams {
                    scope: ritornel_contract::HistoryScope {
                        subject: Some(top_bound_song_subj.clone()),
                        ..ritornel_contract::HistoryScope::default()
                    },
                    direction: ritornel_contract::NeighborDirection::Next,
                    order: None,
                    limit: Some(20),
                    offset: None,
                },
                today,
            )
            .unwrap();
    });
    let neighbors_unbound_prev = slowest(5, || {
        let _ = store
            .history()
            .history_neighbors(
                listener,
                ritornel_contract::HistoryNeighborsParams {
                    scope: ritornel_contract::HistoryScope {
                        subject: Some(heavy_unbound_song_subj.clone()),
                        ..ritornel_contract::HistoryScope::default()
                    },
                    direction: ritornel_contract::NeighborDirection::Previous,
                    order: None,
                    limit: Some(20),
                    offset: None,
                },
                today,
            )
            .unwrap();
    });
    // Worst-case all-music empty landing where `timeOfWeek` matches zero of the
    // 250,000 plays across the entire timeline (shift hour 4 -> 5 after all
    // other read measures; `artist_plays_by_year` and the final rebuild are
    // unaffected by `local_hour`).
    store
        .write(
            WriteRequest {
                method: "test.clear_hour_4",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            |write| {
                write.connection().execute(
                    "UPDATE play_event SET local_hour = 5 WHERE local_hour = 4",
                    [],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    let empty_landing_unmatched_when = slowest(3, || {
        let res = store
            .history()
            .history_sessions(
                listener,
                ritornel_contract::HistorySessionsParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        from_date: Some("2018-06-15".to_owned()),
                        to_date: Some("2018-06-15".to_owned()),
                        time_of_week: Some(ritornel_contract::TimeOfWeek {
                            weekdays: None,
                            from_hour: Some(4),
                            to_hour: Some(4),
                        }),
                        subject: None,
                    }),
                    ..ritornel_contract::HistorySessionsParams::default()
                },
                today,
            )
            .unwrap();
        assert!(res.sessions.is_empty());
        assert!(res.older.is_none());
        assert!(res.newer.is_none());
    });
    // Realistic `history.search` benchmarks on the 250k fixture
    // (`limit: 8`, matching real keystrokes: common 1-letter initial, common
    // 2-letter pair, common word, 2-word artist+title, and no-match — all time
    // and within 2025).
    let year_2025_scope = Some(ritornel_contract::HistoryScope {
        from_date: Some("2025-01-01".to_owned()),
        to_date: Some("2025-12-31".to_owned()),
        ..ritornel_contract::HistoryScope::default()
    });
    let search_call = |query: &str, scope: Option<ritornel_contract::HistoryScope>| {
        store
            .history()
            .history_search(
                listener,
                ritornel_contract::HistorySearchParams {
                    query: query.to_owned(),
                    scope,
                    limit: Some(8),
                },
                today,
            )
            .unwrap()
    };
    let began_cold_search = Instant::now();
    let cold_res = search_call("s", None);
    let search_cold_first = began_cold_search.elapsed();
    let search_index_bytes = store
        .history()
        .search_index_memory_bytes(listener)
        .unwrap()
        .expect("search index built on cold search");
    eprintln!(
        "search index memory: {} bytes ({:.2} MiB; 4x projected ~{:.2} MiB); \
         cold totals: artists={} albums={} songs={}",
        search_index_bytes,
        search_index_bytes as f64 / (1024.0 * 1024.0),
        (search_index_bytes * 4) as f64 / (1024.0 * 1024.0),
        cold_res.totals.artists,
        cold_res.totals.albums,
        cold_res.totals.songs,
    );
    assert!(
        !cold_res.artists.is_empty() && !cold_res.albums.is_empty() && !cold_res.songs.is_empty()
    );
    let search_all_1letter = slowest(5, || {
        let res = search_call("s", None);
        assert!(!res.artists.is_empty() && !res.albums.is_empty() && !res.songs.is_empty());
    });
    let search_all_2letter = slowest(5, || {
        let res = search_call("st", None);
        assert!(!res.artists.is_empty() && !res.albums.is_empty() && !res.songs.is_empty());
    });
    let search_all_word = slowest(5, || {
        let res = search_call("love", None);
        assert!(!res.artists.is_empty() && !res.albums.is_empty() && !res.songs.is_empty());
    });
    let search_all_two_words = slowest(5, || {
        let res = search_call("silver love", None);
        assert!(!res.albums.is_empty() || !res.songs.is_empty());
    });
    let search_all_nomatch = slowest(5, || {
        let res = search_call("zzz", None);
        assert!(res.artists.is_empty() && res.albums.is_empty() && res.songs.is_empty());
    });
    let search_year_1letter = slowest(5, || {
        let res = search_call("s", year_2025_scope.clone());
        assert!(!res.artists.is_empty() && !res.albums.is_empty() && !res.songs.is_empty());
    });
    let search_year_2letter = slowest(5, || {
        let res = search_call("st", year_2025_scope.clone());
        assert!(!res.artists.is_empty() && !res.albums.is_empty() && !res.songs.is_empty());
    });
    let search_year_word = slowest(5, || {
        let res = search_call("love", year_2025_scope.clone());
        assert!(!res.artists.is_empty() && !res.albums.is_empty() && !res.songs.is_empty());
    });
    let search_year_two_words = slowest(5, || {
        let res = search_call("silver love", year_2025_scope.clone());
        assert!(!res.albums.is_empty() || !res.songs.is_empty());
    });
    let search_year_nomatch = slowest(5, || {
        let res = search_call("zzz", year_2025_scope.clone());
        assert!(res.artists.is_empty() && res.albums.is_empty() && res.songs.is_empty());
    });
    // Measure first keystroke after a new counted play once the keep-warm
    // rebuild has run (plus delivery writes confirming they do not invalidate).
    let after_play_account = store
        .history()
        .ensure_service_account("lastfm", "size-bench-play", None)
        .unwrap();
    let after_play_batch = ritornel_source::Batch {
        records: vec![ritornel_source::ImportRecord {
            source_key: b"bench-after-play-1".to_vec(),
            played_at_ms: NOW - 60_000,
            track: ritornel_source::TrackText {
                artist: "Silver Pines".to_owned(),
                album: Some("Love Letters".to_owned()),
                title: "Starlight".to_owned(),
            },
            ids: ritornel_source::Identifiers::default(),
            payload_json: "{}".to_owned(),
        }],
        span: ritornel_source::Span {
            from_ms: NOW - 120_000,
            to_ms: NOW,
        },
        cursor: r#"{"readBefore":1}"#.to_owned(),
    };
    store
        .history()
        .ingest(crate::Observations::Imports {
            account: after_play_account,
            batch: &after_play_batch,
            full: false,
        })
        .unwrap();
    let warm_cancel = crate::SearchWarmCancel::new();
    let warmed = store
        .history()
        .warm_search_index(listener, &warm_cancel)
        .unwrap();
    assert!(warmed, "new counted play must trigger keep-warm rebuild");
    let began_after_play = Instant::now();
    let after_play_res = search_call("s", None);
    let search_after_play_warm = began_after_play.elapsed();
    assert!(!after_play_res.artists.is_empty() && !after_play_res.songs.is_empty());
    let span_about_bound_artist = slowest(5, || {
        let res = store
            .history()
            .history_span(
                listener,
                ritornel_contract::HistorySpanParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        subject: Some(ritornel_contract::HistorySubject::artist_id(artist.into())),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    by: ritornel_contract::SpanGranularity::Year,
                    top: None,
                    layers: None,
                },
                today,
            )
            .unwrap();
        assert!(res.about.is_some());
    });
    let span_about_bound_album = slowest(5, || {
        let res = store
            .history()
            .history_span(
                listener,
                ritornel_contract::HistorySpanParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        subject: Some(ritornel_contract::HistorySubject::Album {
                            album: Some(album),
                            artist_key: None,
                            key: None,
                        }),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    by: ritornel_contract::SpanGranularity::Year,
                    top: None,
                    layers: None,
                },
                today,
            )
            .unwrap();
        assert!(res.about.is_some());
    });
    let span_about_bound_song = slowest(5, || {
        let res = store
            .history()
            .history_span(
                listener,
                ritornel_contract::HistorySpanParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        subject: Some(top_bound_song_subj.clone()),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    by: ritornel_contract::SpanGranularity::Year,
                    top: None,
                    layers: None,
                },
                today,
            )
            .unwrap();
        assert!(res.about.is_some());
    });
    let span_about_unbound_song = slowest(5, || {
        let res = store
            .history()
            .history_span(
                listener,
                ritornel_contract::HistorySpanParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        subject: Some(heavy_unbound_song_subj.clone()),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    by: ritornel_contract::SpanGranularity::Year,
                    top: None,
                    layers: None,
                },
                today,
            )
            .unwrap();
        assert!(res.about.is_some());
    });
    let month_scope = ritornel_contract::HistoryScope {
        from_date: Some("2026-08-01".to_owned()),
        to_date: Some("2026-08-31".to_owned()),
        ..ritornel_contract::HistoryScope::default()
    };
    let month_days_span = slowest(5, || {
        let res = store
            .history()
            .history_span(
                listener,
                ritornel_contract::HistorySpanParams {
                    scope: Some(month_scope.clone()),
                    by: ritornel_contract::SpanGranularity::Day,
                    top: None,
                    layers: None,
                },
                today,
            )
            .unwrap();
        assert!(!res.buckets.is_empty());
        assert!(
            res.buckets
                .iter()
                .all(|b| b.first_played_at_ms.is_some() && b.last_played_at_ms.is_some())
        );
    });
    let month_day_hour_all = slowest(5, || {
        let res = store
            .history()
            .history_span(
                listener,
                ritornel_contract::HistorySpanParams {
                    scope: Some(month_scope.clone()),
                    by: ritornel_contract::SpanGranularity::DayHour,
                    top: None,
                    layers: None,
                },
                today,
            )
            .unwrap();
        assert!(!res.buckets.is_empty());
    });
    let month_day_hour_heavy_artist = slowest(5, || {
        let res = store
            .history()
            .history_span(
                listener,
                ritornel_contract::HistorySpanParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        from_date: Some("2026-08-01".to_owned()),
                        to_date: Some("2026-08-31".to_owned()),
                        subject: Some(ritornel_contract::HistorySubject::artist_id(artist.into())),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    by: ritornel_contract::SpanGranularity::DayHour,
                    top: None,
                    layers: Some(ritornel_contract::SpanLayers::Albums),
                },
                today,
            )
            .unwrap();
        assert!(!res.buckets.is_empty());
        assert!(!res.series.is_empty());
    });
    let month_day_hour_cohorts = slowest(5, || {
        let res = store
            .history()
            .history_span(
                listener,
                ritornel_contract::HistorySpanParams {
                    scope: Some(month_scope.clone()),
                    by: ritornel_contract::SpanGranularity::DayHour,
                    top: None,
                    layers: Some(ritornel_contract::SpanLayers::ArtistFirstPlayedYear),
                },
                today,
            )
            .unwrap();
        assert!(!res.buckets.is_empty());
        assert!(!res.series.is_empty());
    });
    let year_scope = ritornel_contract::HistoryScope {
        from_date: Some("2025-01-01".to_owned()),
        to_date: Some("2025-12-31".to_owned()),
        ..ritornel_contract::HistoryScope::default()
    };
    let year_days_all = slowest(5, || {
        let res = store
            .history()
            .history_span(
                listener,
                ritornel_contract::HistorySpanParams {
                    scope: Some(year_scope.clone()),
                    by: ritornel_contract::SpanGranularity::Day,
                    top: None,
                    layers: None,
                },
                today,
            )
            .unwrap();
        assert!(res.buckets.len() > 300);
    });
    let year_days_cohorts = slowest(5, || {
        let res = store
            .history()
            .history_span(
                listener,
                ritornel_contract::HistorySpanParams {
                    scope: Some(year_scope.clone()),
                    by: ritornel_contract::SpanGranularity::Day,
                    top: None,
                    layers: Some(ritornel_contract::SpanLayers::ArtistFirstPlayedYear),
                },
                today,
            )
            .unwrap();
        assert!(res.buckets.len() > 300);
        assert!(!res.series.is_empty());
    });
    let span_adj_day_all = slowest(5, || {
        let res = store
            .history()
            .history_span(
                listener,
                ritornel_contract::HistorySpanParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        from_date: Some("2025-12-31".to_owned()),
                        to_date: Some("2025-12-31".to_owned()),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    by: ritornel_contract::SpanGranularity::Day,
                    top: None,
                    layers: None,
                },
                today,
            )
            .unwrap();
        assert!(res.previous_date.is_some());
        assert!(res.next_date.is_some());
    });
    let span_adj_day_artist = slowest(5, || {
        let res = store
            .history()
            .history_span(
                listener,
                ritornel_contract::HistorySpanParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        from_date: Some("2025-12-31".to_owned()),
                        to_date: Some("2025-12-31".to_owned()),
                        subject: Some(ritornel_contract::HistorySubject::artist_id(artist.into())),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    by: ritornel_contract::SpanGranularity::Day,
                    top: None,
                    layers: None,
                },
                today,
            )
            .unwrap();
        assert!(res.previous_date.is_some());
        assert!(res.next_date.is_some());
    });
    let span_adj_day_unbound_song = slowest(5, || {
        let res = store
            .history()
            .history_span(
                listener,
                ritornel_contract::HistorySpanParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        from_date: Some("2025-06-15".to_owned()),
                        to_date: Some("2025-06-15".to_owned()),
                        subject: Some(heavy_unbound_song_subj.clone()),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    by: ritornel_contract::SpanGranularity::Day,
                    top: None,
                    layers: None,
                },
                today,
            )
            .unwrap();
        assert!(res.previous_date.is_some() || res.next_date.is_some());
    });
    let span_adj_day_when = slowest(5, || {
        let res = store
            .history()
            .history_span(
                listener,
                ritornel_contract::HistorySpanParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        from_date: Some("2025-12-31".to_owned()),
                        to_date: Some("2025-12-31".to_owned()),
                        time_of_week: Some(ritornel_contract::TimeOfWeek {
                            weekdays: Some(vec![
                                ritornel_contract::Weekday::Saturday,
                                ritornel_contract::Weekday::Sunday,
                            ]),
                            from_hour: Some(18),
                            to_hour: Some(23),
                        }),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    by: ritornel_contract::SpanGranularity::Day,
                    top: None,
                    layers: None,
                },
                today,
            )
            .unwrap();
        assert!(res.previous_date.is_some());
        assert!(res.next_date.is_some());
    });
    let span_adj_day_unmatched_when = slowest(5, || {
        let res = store
            .history()
            .history_span(
                listener,
                ritornel_contract::HistorySpanParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        from_date: Some("2025-12-31".to_owned()),
                        to_date: Some("2025-12-31".to_owned()),
                        time_of_week: Some(ritornel_contract::TimeOfWeek {
                            weekdays: None,
                            from_hour: Some(4),
                            to_hour: Some(4),
                        }),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    by: ritornel_contract::SpanGranularity::Day,
                    top: None,
                    layers: None,
                },
                today,
            )
            .unwrap();
        assert!(res.previous_date.is_none() || res.next_date.is_none() || res.plays == 0);
    });
    let five_serial_sum =
        stream + all_time_span_month + all_time_artists_6 + all_time_albums_6 + all_time_songs_6;
    eprintln!(
        "fixture shape: {} distinct artists, {} distinct albums, {} distinct songs\n\
         counts of every song ({} songs): {songs:?}\n\
         one artist's plays by year ({} years): {years:?}\n\
         an artist's page ({} plays): {artist_page:?}\n\
         an album's page: {album_page:?}\n\
         Lean back's facts: {lean_back:?}\n\
         the History tab's stream: {stream:?}\n\
         all-time overview (stream / month / month-cohorts / artists-6 / albums-6 / songs-6): \
         {stream:?} / {all_time_span_month:?} / {all_time_span_month_cohorts:?} / \
         {all_time_artists_6:?} / {all_time_albums_6:?} / {all_time_songs_6:?}\n\
         all-time five (serial sum / 5-thread concurrent): \
         {five_serial_sum:?} / {five_parallel:?}\n\
         the import report: {report:?}\n\
         History's artists: {artists:?}\n\
         History's albums: {albums:?}\n\
         month artists / albums: {month_artists:?} / {month_albums:?}\n\
         year artists / songs: {year_artists:?} / {year_songs:?}\n\
         lifetime songs (first / warm): {first_lifetime_songs:?} / {lifetime_songs:?}\n\
         album songs / song albums: {album_songs:?} / {song_albums:?}\n\
         lifetime weekend artists: {lifetime_weekend_artists:?}\n\
         lifetime per-day / per-hour span: {lifetime_days_span:?} / {lifetime_hours_span:?}\n\
         plays around (30) / page (500): {around_plays:?} / {plays_page_500:?}\n\
         whole-session (heavy artist / rare song / all-music / open): {artist_sessions:?} / \
         {rare_song_sessions:?} / {all_music_sessions:?} / {open_session_with_subject:?}\n\
         session middle gap ({gap_span_len}p; after / before, limit 50): \
         {session_middle_gap_after:?} / {session_middle_gap_before:?}\n\
         sessions scroll (all-music day {busiest_day_str} {}s/{}p / \
         before {}s/{}p / after {}s/{}p): {all_music_sessions_day:?} / \
         {all_music_sessions_before:?} / {all_music_sessions_after:?}\n\
         sessions scroll subject (bound before / after; unbound before / after): \
         {subject_sessions_before:?} / {subject_sessions_after:?}; \
         {unbound_subject_sessions_before:?} / {unbound_subject_sessions_after:?}\n\
         heavy unbound artist ({heavy_unbound_plays_count} plays; plays / sessions / span / song): \
         {unbound_artist_plays:?} / {unbound_artist_sessions:?} / {unbound_artist_span_songs:?} / \
         {unbound_song_plays:?}\n\
         span top artists (years / 1y months / 1m days): {span_top_artists_years_all:?} / \
         {span_top_artists_months_year:?} / {span_top_artists_days_month:?}\n\
         span top heavy artist (albums years / songs 1m days): \
         {span_top_albums_years_artist:?} / {span_top_songs_days_artist:?}\n\
         span top all-time hours (artists / songs): \
         {span_top_artists_hours_all:?} / {span_top_songs_hours_all:?}\n\
         session walk to 4,096 bound (50-play tail): {session_walk_bound:?}\n\
         filters (quiet artists/songs; 1y new songs / came-back artists / 10y only-then songs): \
         {all_time_gone_quiet_artists:?} / {all_time_gone_quiet_songs:?}; \
         {year_new_songs:?} / {year_came_back_artists:?} / {ten_year_only_then_songs:?}\n\
         per-row series (all-time artists/songs by year, limit 50): \
         {all_time_artists_series_year:?} / {all_time_songs_series_year:?}\n\
         neighbors (bound next / heavy unbound prev): \
         {neighbors_bound_next:?} / {neighbors_unbound_prev:?}\n\
         empty landing (all-music, unmatched when over 250k plays): \
         {empty_landing_unmatched_when:?}\n\
         search cold first ('s'): {search_cold_first:?}\n\
         search after play (keep-warm, 's'): {search_after_play_warm:?}\n\
         search all-time ('s' / 'st' / 'love' / 'silver love' / 'zzz'): \
         {search_all_1letter:?} / {search_all_2letter:?} / {search_all_word:?} / \
         {search_all_two_words:?} / {search_all_nomatch:?}\n\
         search 1-year ('s' / 'st' / 'love' / 'silver love' / 'zzz'): \
         {search_year_1letter:?} / {search_year_2letter:?} / {search_year_word:?} / \
         {search_year_two_words:?} / {search_year_nomatch:?}\n\
         span with about (bound artist / bound album / bound song / top unbound song): \
         {span_about_bound_artist:?} / {span_about_bound_album:?} / \
         {span_about_bound_song:?} / {span_about_unbound_song:?}\n\
         month span (by day / day_hour all / day_hour heavy artist / day_hour cohorts): \
         {month_days_span:?} / {month_day_hour_all:?} / {month_day_hour_heavy_artist:?} / \
         {month_day_hour_cohorts:?}\n\
         year span by day (plain / artist_first_played_year cohorts): \
         {year_days_all:?} / {year_days_cohorts:?}\n\
         span adjacent dates (day all / bound artist / unbound song / when / unmatched when): \
         {span_adj_day_all:?} / {span_adj_day_artist:?} / {span_adj_day_unbound_song:?} / \
         {span_adj_day_when:?} / {span_adj_day_unmatched_when:?}",
        distinct_artists,
        distinct_albums,
        distinct_songs,
        counts.len(),
        store.artist_plays_by_year(listener, artist).unwrap().len(),
        page.plays,
        day_shape.0,
        day_shape.1,
        before_shape.0,
        before_shape.1,
        after_shape.0,
        after_shape.1,
    );
    assert!(
        stream.as_millis() < 300,
        "all-time history.stream too slow: {stream:?}"
    );
    assert!(
        all_time_span_month.as_millis() < 300,
        "all-time history.span (month) too slow: {all_time_span_month:?}"
    );
    assert!(
        all_time_span_month_cohorts.as_millis() < 300,
        "all-time history.span (month, artist_first_played_year) too slow: \
         {all_time_span_month_cohorts:?}"
    );
    assert!(
        all_time_artists_6.as_millis() < 300,
        "all-time history.artists (limit 6) too slow: {all_time_artists_6:?}"
    );
    assert!(
        all_time_albums_6.as_millis() < 300,
        "all-time history.albums (limit 6) too slow: {all_time_albums_6:?}"
    );
    assert!(
        all_time_songs_6.as_millis() < 300,
        "all-time history.songs (limit 6) too slow: {all_time_songs_6:?}"
    );
    assert!(
        five_parallel.as_millis() < 500,
        "five all-time overview reads (5-thread concurrent) too slow: {five_parallel:?}"
    );
    assert!(
        month_artists.as_millis() < 100,
        "month artists too slow: {month_artists:?}"
    );
    assert!(
        month_albums.as_millis() < 100,
        "month albums too slow: {month_albums:?}"
    );
    assert!(
        year_artists.as_millis() < 250,
        "year artists too slow: {year_artists:?}"
    );
    assert!(
        year_songs.as_millis() < 350,
        "year songs too slow: {year_songs:?}"
    );
    assert!(
        lifetime_songs.as_millis() < 300,
        "lifetime songs too slow: {lifetime_songs:?}"
    );
    assert!(
        album_songs.as_millis() < 50,
        "album songs too slow: {album_songs:?}"
    );
    assert!(
        song_albums.as_millis() < 50,
        "song albums too slow: {song_albums:?}"
    );
    assert!(
        lifetime_weekend_artists.as_millis() < 500,
        "lifetime weekend artists too slow: {lifetime_weekend_artists:?}"
    );
    assert!(
        lifetime_days_span.as_millis() < 500,
        "lifetime per-day span too slow: {lifetime_days_span:?}"
    );
    assert!(
        around_plays.as_millis() < 50,
        "around plays too slow: {around_plays:?}"
    );
    assert!(
        plays_page_500.as_millis() < 200,
        "500-play page with marks too slow: {plays_page_500:?}"
    );
    assert!(
        artist_sessions.as_millis() < 150,
        "heavy-artist whole-session page too slow: {artist_sessions:?}"
    );
    assert!(
        rare_song_sessions.as_millis() < 50,
        "rare-song whole-session page too slow: {rare_song_sessions:?}"
    );
    assert!(
        open_session_with_subject.as_millis() < 100,
        "open session with subject too slow: {open_session_with_subject:?}"
    );
    assert!(
        session_middle_gap_after.as_millis() < 50,
        "middle-gap afterPlayId+untilPlayId too slow: {session_middle_gap_after:?}"
    );
    assert!(
        session_middle_gap_before.as_millis() < 50,
        "middle-gap beforePlayId+untilPlayId too slow: {session_middle_gap_before:?}"
    );
    assert!(
        all_music_sessions.as_millis() < 150,
        "all-music sessions page too slow: {all_music_sessions:?}"
    );
    assert!(
        all_music_sessions_before.as_millis() < 50,
        "all-music sessions before cursor too slow: {all_music_sessions_before:?}"
    );
    assert!(
        all_music_sessions_after.as_millis() < 50,
        "all-music sessions after cursor too slow: {all_music_sessions_after:?}"
    );
    assert!(
        subject_sessions_before.as_millis() < 80,
        "bound subject sessions before cursor too slow: {subject_sessions_before:?}"
    );
    assert!(
        subject_sessions_after.as_millis() < 80,
        "bound subject sessions after cursor too slow: {subject_sessions_after:?}"
    );
    assert!(
        unbound_subject_sessions_before.as_millis() < 80,
        "unbound subject sessions before cursor too slow: {unbound_subject_sessions_before:?}"
    );
    assert!(
        unbound_subject_sessions_after.as_millis() < 80,
        "unbound subject sessions after cursor too slow: {unbound_subject_sessions_after:?}"
    );
    assert!(
        unbound_artist_plays.as_millis() < 100,
        "heavy unbound artist plays too slow: {unbound_artist_plays:?}"
    );
    assert!(
        unbound_artist_sessions.as_millis() < 150,
        "heavy unbound artist sessions too slow: {unbound_artist_sessions:?}"
    );
    assert!(
        unbound_artist_span_songs.as_millis() < 150,
        "heavy unbound artist span (top songs) too slow: {unbound_artist_span_songs:?}"
    );
    assert!(
        unbound_song_plays.as_millis() < 100,
        "unbound song plays too slow: {unbound_song_plays:?}"
    );
    assert!(
        lifetime_hours_span.as_millis() < 500,
        "lifetime per-hour span too slow: {lifetime_hours_span:?}"
    );
    assert!(
        span_top_artists_years_all.as_millis() < 350,
        "span top artists by year (all time) too slow: {span_top_artists_years_all:?}"
    );
    assert!(
        span_top_artists_months_year.as_millis() < 150,
        "span top artists by month (1 year) too slow: {span_top_artists_months_year:?}"
    );
    assert!(
        span_top_artists_days_month.as_millis() < 50,
        "span top artists by day (1 month) too slow: {span_top_artists_days_month:?}"
    );
    assert!(
        span_top_albums_years_artist.as_millis() < 50,
        "span top albums by year (heavy artist) too slow: {span_top_albums_years_artist:?}"
    );
    assert!(
        span_top_songs_days_artist.as_millis() < 50,
        "span top songs by day (heavy artist, 1 month) too slow: {span_top_songs_days_artist:?}"
    );
    assert!(
        span_top_artists_hours_all.as_millis() < 450,
        "span top artists by hour (all time) too slow: {span_top_artists_hours_all:?}"
    );
    assert!(
        span_top_songs_hours_all.as_millis() < 450,
        "span top songs by hour (all time) too slow: {span_top_songs_hours_all:?}"
    );
    assert!(
        session_walk_bound.as_millis() < 150,
        "4,096-play session walk to bound too slow: {session_walk_bound:?}"
    );
    assert!(
        all_time_gone_quiet_artists.as_millis() < 300,
        "all-time gone_quiet artists too slow: {all_time_gone_quiet_artists:?}"
    );
    assert!(
        all_time_gone_quiet_songs.as_millis() < 300,
        "all-time gone_quiet songs too slow: {all_time_gone_quiet_songs:?}"
    );
    assert!(
        year_new_songs.as_millis() < 300,
        "1-year new songs too slow: {year_new_songs:?}"
    );
    assert!(
        year_came_back_artists.as_millis() < 300,
        "1-year came_back artists too slow: {year_came_back_artists:?}"
    );
    assert!(
        ten_year_only_then_songs.as_millis() < 300,
        "10-year only_then songs too slow: {ten_year_only_then_songs:?}"
    );
    assert!(
        all_time_artists_series_year.as_millis() < 300,
        "all-time artists with seriesBy=year too slow: {all_time_artists_series_year:?}"
    );
    assert!(
        all_time_songs_series_year.as_millis() < 300,
        "all-time songs with seriesBy=year too slow: {all_time_songs_series_year:?}"
    );
    assert!(
        neighbors_bound_next.as_millis() < 100,
        "neighbors (bound next) too slow: {neighbors_bound_next:?}"
    );
    assert!(
        neighbors_unbound_prev.as_millis() < 100,
        "neighbors (unbound prev) too slow: {neighbors_unbound_prev:?}"
    );
    assert!(
        empty_landing_unmatched_when.as_millis() < 150,
        "all-music empty landing with unmatched when too slow: {empty_landing_unmatched_when:?}"
    );
    assert!(
        search_cold_first.as_millis() < 600,
        "cold first history.search build too slow: {search_cold_first:?}"
    );
    assert!(
        search_after_play_warm.as_millis() < 50,
        "first keystroke after play (keep-warm) too slow: {search_after_play_warm:?}"
    );
    assert!(
        search_all_1letter.as_millis() < 50,
        "all-time history.search ('s') too slow: {search_all_1letter:?}"
    );
    assert!(
        search_all_2letter.as_millis() < 50,
        "all-time history.search ('st') too slow: {search_all_2letter:?}"
    );
    assert!(
        search_all_word.as_millis() < 50,
        "all-time history.search ('love') too slow: {search_all_word:?}"
    );
    assert!(
        search_all_two_words.as_millis() < 50,
        "all-time history.search ('silver love') too slow: {search_all_two_words:?}"
    );
    assert!(
        search_all_nomatch.as_millis() < 20,
        "all-time history.search (no-match 'zzz') too slow: {search_all_nomatch:?}"
    );
    assert!(
        search_year_1letter.as_millis() < 50,
        "1-year history.search ('s') too slow: {search_year_1letter:?}"
    );
    assert!(
        search_year_2letter.as_millis() < 50,
        "1-year history.search ('st') too slow: {search_year_2letter:?}"
    );
    assert!(
        search_year_word.as_millis() < 50,
        "1-year history.search ('love') too slow: {search_year_word:?}"
    );
    assert!(
        search_year_two_words.as_millis() < 50,
        "1-year history.search ('silver love') too slow: {search_year_two_words:?}"
    );
    assert!(
        search_year_nomatch.as_millis() < 20,
        "1-year history.search (no-match 'zzz') too slow: {search_year_nomatch:?}"
    );
    assert!(
        span_about_bound_artist.as_millis() < 50,
        "history.span with about (bound artist) too slow: {span_about_bound_artist:?}"
    );
    assert!(
        span_about_bound_album.as_millis() < 50,
        "history.span with about (bound album) too slow: {span_about_bound_album:?}"
    );
    assert!(
        span_about_bound_song.as_millis() < 50,
        "history.span with about (bound song) too slow: {span_about_bound_song:?}"
    );
    assert!(
        span_about_unbound_song.as_millis() < 50,
        "history.span with about (top unbound song) too slow: {span_about_unbound_song:?}"
    );
    assert!(
        month_days_span.as_millis() < 50,
        "month history.span (by day with first/last) too slow: {month_days_span:?}"
    );
    assert!(
        month_day_hour_all.as_millis() < 100,
        "month history.span (by day_hour, all music) too slow: {month_day_hour_all:?}"
    );
    assert!(
        month_day_hour_heavy_artist.as_millis() < 100,
        "month history.span (by day_hour, heavy artist) too slow: {month_day_hour_heavy_artist:?}"
    );
    assert!(
        month_day_hour_cohorts.as_millis() < 100,
        "month history.span (by day_hour, cohorts) too slow: {month_day_hour_cohorts:?}"
    );
    assert!(
        year_days_all.as_millis() < 100,
        "year history.span (by day, all music) too slow: {year_days_all:?}"
    );
    assert!(
        year_days_cohorts.as_millis() < 100,
        "year history.span (by day, artist_first_played_year cohorts) \
         too slow: {year_days_cohorts:?}"
    );
    assert!(
        span_adj_day_all.as_millis() < 50,
        "history.span adjacent dates (all-music day) too slow: {span_adj_day_all:?}"
    );
    assert!(
        span_adj_day_artist.as_millis() < 50,
        "history.span adjacent dates (bound artist day) too slow: {span_adj_day_artist:?}"
    );
    assert!(
        span_adj_day_unbound_song.as_millis() < 50,
        "history.span adjacent dates (unbound song day) too slow: {span_adj_day_unbound_song:?}"
    );
    assert!(
        span_adj_day_when.as_millis() < 50,
        "history.span adjacent dates (all-music with when) too slow: {span_adj_day_when:?}"
    );
    assert!(
        span_adj_day_unmatched_when.as_millis() < 150,
        "history.span adjacent dates (unmatched when) too slow: {span_adj_day_unmatched_when:?}"
    );
    // What a change to the catalog adds to its write, where nothing of it
    // moves a play.
    let catalog = slowest(3, || {
        store
            .write(
                WriteRequest {
                    method: "test.catalog_changed",
                    command: None,
                    client: None,
                }
                .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
                |write| {
                    ritornel_history::catalog_changed(write, None)?;
                    Ok(String::new())
                },
            )
            .unwrap();
    });
    let began = Instant::now();
    store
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
    let rebuild = began.elapsed();
    let matched = store.history().import_report(account, 0).unwrap();
    eprintln!(
        "a change to the catalog: {catalog:?}\n\
         a full rebuild: {rebuild:?}\n\
         plays {}, matched {}",
        matched.plays, matched.matched_plays,
    );
}

#[test]
#[ignore = "slow: 250,000 plays; measures serialized JSON response sizes"]
fn response_sizes() {
    const PLAYS: usize = 250_000;
    let invented = library(860);
    let store = &invented.store;
    let account = store
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let listener = store.history().default_listener().unwrap().unwrap();
    zone(store, listener);
    let _took = import(store, account, PLAYS);

    use ritornel_contract::MAX_MESSAGE_BYTES;
    const QUARTER_MAX_MESSAGE_BYTES: usize = MAX_MESSAGE_BYTES / 4;
    let today = Today {
        now_ms: NOW,
        year: 2026,
        month: 11,
        date: 20261115,
    };
    let year_scope = ritornel_contract::HistoryScope {
        from_date: Some("2025-11-15".to_owned()),
        to_date: Some("2026-11-15".to_owned()),
        ..ritornel_contract::HistoryScope::default()
    };
    let day_hour_64_scope = ritornel_contract::HistoryScope {
        from_date: Some("2026-09-13".to_owned()),
        to_date: Some("2026-11-15".to_owned()),
        ..ritornel_contract::HistoryScope::default()
    };
    let day_hour_31_scope = ritornel_contract::HistoryScope {
        from_date: Some("2026-10-16".to_owned()),
        to_date: Some("2026-11-15".to_owned()),
        ..ritornel_contract::HistoryScope::default()
    };
    let artist = favourite(store);
    let heavy_bound_album_subj = store
        .history()
        .heard_albums(
            listener,
            ritornel_contract::HeardListParams {
                limit: Some(50),
                ..ritornel_contract::HeardListParams::default()
            },
            today,
        )
        .unwrap()
        .albums
        .into_iter()
        .find(|a| a.release_group_id.is_some())
        .and_then(|a| a.subject)
        .unwrap();
    let heavy_unbound_subj = store
        .history()
        .heard_artists(
            listener,
            ritornel_contract::HeardListParams {
                limit: Some(50),
                ..ritornel_contract::HeardListParams::default()
            },
            today,
        )
        .unwrap()
        .artists
        .into_iter()
        .find(|a| a.artist_id.is_none())
        .and_then(|a| a.subject)
        .unwrap();

    fn json_len<T: serde::Serialize>(v: &T) -> usize {
        serde_json::to_vec(v).unwrap().len()
    }
    let layer_cells = |s: &ritornel_contract::HistorySpan| -> usize {
        s.buckets.iter().map(|b| b.layers.len()).sum()
    };
    let span_for = |subj: ritornel_contract::HistorySubject,
                    by: ritornel_contract::SpanGranularity,
                    dated: Option<&ritornel_contract::HistoryScope>,
                    layers: Option<ritornel_contract::SpanLayers>| {
        let mut scope = dated.cloned().unwrap_or_default();
        scope.subject = Some(subj);
        store
            .history()
            .history_span(
                listener,
                ritornel_contract::HistorySpanParams {
                    scope: Some(scope),
                    by,
                    top: None,
                    layers,
                },
                today,
            )
            .unwrap()
    };

    let span_all = |scope: Option<ritornel_contract::HistoryScope>,
                    by: ritornel_contract::SpanGranularity,
                    layers: Option<ritornel_contract::SpanLayers>| {
        store
            .history()
            .history_span(
                listener,
                ritornel_contract::HistorySpanParams {
                    scope,
                    by,
                    top: None,
                    layers,
                },
                today,
            )
            .unwrap()
    };

    // (a) Spans across all granularities (366-day day, all-time year/month/hour,
    // 64d & 31d day_hour).
    let year_day_plain = span_all(
        Some(year_scope.clone()),
        ritornel_contract::SpanGranularity::Day,
        None,
    );
    let year_day_cohorts = span_all(
        Some(year_scope.clone()),
        ritornel_contract::SpanGranularity::Day,
        Some(ritornel_contract::SpanLayers::ArtistFirstPlayedYear),
    );
    let stream_resp = store.history().history_stream(listener, today).unwrap();
    let all_month_plain = span_all(None, ritornel_contract::SpanGranularity::Month, None);
    let all_month_cohorts = span_all(
        None,
        ritornel_contract::SpanGranularity::Month,
        Some(ritornel_contract::SpanLayers::ArtistFirstPlayedYear),
    );
    let all_year_plain = span_all(None, ritornel_contract::SpanGranularity::Year, None);
    let all_year_cohorts = span_all(
        None,
        ritornel_contract::SpanGranularity::Year,
        Some(ritornel_contract::SpanLayers::ArtistFirstPlayedYear),
    );
    let all_hour_plain = span_all(None, ritornel_contract::SpanGranularity::Hour, None);
    let all_hour_cohorts = span_all(
        None,
        ritornel_contract::SpanGranularity::Hour,
        Some(ritornel_contract::SpanLayers::ArtistFirstPlayedYear),
    );
    let dh64_plain = span_all(
        Some(day_hour_64_scope.clone()),
        ritornel_contract::SpanGranularity::DayHour,
        None,
    );
    let dh64_cohorts = span_all(
        Some(day_hour_64_scope.clone()),
        ritornel_contract::SpanGranularity::DayHour,
        Some(ritornel_contract::SpanLayers::ArtistFirstPlayedYear),
    );
    let dh31_plain = span_all(
        Some(day_hour_31_scope.clone()),
        ritornel_contract::SpanGranularity::DayHour,
        None,
    );
    let dh31_cohorts = span_all(
        Some(day_hour_31_scope),
        ritornel_contract::SpanGranularity::DayHour,
        Some(ritornel_contract::SpanLayers::ArtistFirstPlayedYear),
    );
    let songs_500 = store
        .history()
        .heard_songs(
            listener,
            ritornel_contract::HeardListParams {
                limit: Some(500),
                ..ritornel_contract::HeardListParams::default()
            },
            today,
        )
        .unwrap();
    let songs_250 = store
        .history()
        .heard_songs(
            listener,
            ritornel_contract::HeardListParams {
                limit: Some(250),
                ..ritornel_contract::HeardListParams::default()
            },
            today,
        )
        .unwrap();

    // (b) Explicit artist (`albums`) and album (`songs`) layers on the 250k fixture
    // (366-day max for `by: "day"`, all-time for `by: "month"`).
    let bound_art_day = span_for(
        ritornel_contract::HistorySubject::artist_id(artist.into()),
        ritornel_contract::SpanGranularity::Day,
        Some(&year_scope),
        Some(ritornel_contract::SpanLayers::Albums),
    );
    let bound_art_month = span_for(
        ritornel_contract::HistorySubject::artist_id(artist.into()),
        ritornel_contract::SpanGranularity::Month,
        None,
        Some(ritornel_contract::SpanLayers::Albums),
    );
    let unbound_art_day = span_for(
        heavy_unbound_subj.clone(),
        ritornel_contract::SpanGranularity::Day,
        Some(&year_scope),
        Some(ritornel_contract::SpanLayers::Albums),
    );
    let unbound_art_month = span_for(
        heavy_unbound_subj,
        ritornel_contract::SpanGranularity::Month,
        None,
        Some(ritornel_contract::SpanLayers::Albums),
    );
    let bound_alb_day = span_for(
        heavy_bound_album_subj.clone(),
        ritornel_contract::SpanGranularity::Day,
        Some(&year_scope),
        Some(ritornel_contract::SpanLayers::Songs),
    );
    let bound_alb_month = span_for(
        heavy_bound_album_subj,
        ritornel_contract::SpanGranularity::Month,
        None,
        Some(ritornel_contract::SpanLayers::Songs),
    );

    // (c) Songs with many album appearances on the 250k fixture (max permitted limit = 500).
    let songs_100 = store
        .history()
        .heard_songs(
            listener,
            ritornel_contract::HeardListParams {
                limit: Some(100),
                ..ritornel_contract::HeardListParams::default()
            },
            today,
        )
        .unwrap();
    let (max_albs, max_song_bytes) = songs_500
        .songs
        .iter()
        .map(|s| (s.albums.len(), json_len(s)))
        .max()
        .unwrap_or((0, 0));

    // Stress cases: (1) a 50-album prolific artist played across 365 days,
    // (2) a 60-track box-set album played across 200 days, and (3) a single
    // song heard across 50 compilation albums.
    let stress_account = store
        .history()
        .ensure_service_account("lastfm", "size-stress", None)
        .unwrap();
    let mut stress_records: Vec<ImportRecord> = Vec::new();
    for day in 0..365i64 {
        for slot in 0..3i64 {
            let alb = (day * 3 + slot) % 50;
            stress_records.push(ImportRecord {
                source_key: format!("prolific-{day}-{slot}").into_bytes(),
                played_at_ms: NOW - (day + 1) * 86_400_000 + slot * 600_000,
                track: TrackText {
                    artist: "Prolific Discography Artist".to_owned(),
                    album: Some(format!("Discography Release Vol. {alb:02}")),
                    title: format!("Cut {:02}", (day + slot) % 12),
                },
                ids: Identifiers::default(),
                payload_json: "{}".to_owned(),
            });
        }
    }
    for day in 0..200i64 {
        for slot in 0..4i64 {
            let tr = (day * 4 + slot) % 60;
            stress_records.push(ImportRecord {
                source_key: format!("boxset-{day}-{slot}").into_bytes(),
                played_at_ms: NOW - (day + 1) * 86_400_000 + (slot + 5) * 600_000,
                track: TrackText {
                    artist: "Box Set Composer".to_owned(),
                    album: Some("Complete Works Anthology".to_owned()),
                    title: format!("Anthology Movement {tr:02}"),
                },
                ids: Identifiers::default(),
                payload_json: "{}".to_owned(),
            });
        }
    }
    for i in 0..50u64 {
        stress_records.push(ImportRecord {
            source_key: format!("size-comp-{i}").into_bytes(),
            played_at_ms: NOW - (i as i64 + 1) * 3_600_000,
            track: TrackText {
                artist: "Compilation Heavy Artist".to_owned(),
                album: Some(format!("Greatest Hits & Compilations Vol. {i:02}")),
                title: "Ubiquitous Classic".to_owned(),
            },
            ids: Identifiers::default(),
            payload_json: "{}".to_owned(),
        });
    }
    store
        .history()
        .ingest(Observations::Imports {
            account: stress_account,
            batch: &Batch {
                records: stress_records,
                span: Span {
                    from_ms: NOW - 400 * 86_400_000,
                    to_ms: NOW,
                },
                cursor: r#"{"readBefore":1}"#.to_owned(),
            },
            full: false,
        })
        .unwrap();

    let prolific_art_day = span_for(
        ritornel_contract::HistorySubject::artist_key("prolific discography artist".to_owned()),
        ritornel_contract::SpanGranularity::Day,
        Some(&year_scope),
        Some(ritornel_contract::SpanLayers::Albums),
    );
    let boxset_alb_day = span_for(
        ritornel_contract::HistorySubject::album_keys(
            "box set composer".to_owned(),
            "complete works anthology".to_owned(),
        ),
        ritornel_contract::SpanGranularity::Day,
        Some(&year_scope),
        Some(ritornel_contract::SpanLayers::Songs),
    );
    let comp_song_page = store
        .history()
        .heard_songs(
            listener,
            ritornel_contract::HeardListParams {
                scope: Some(ritornel_contract::HistoryScope {
                    subject: Some(ritornel_contract::HistorySubject::artist_key(
                        "compilation heavy artist".to_owned(),
                    )),
                    ..ritornel_contract::HistoryScope::default()
                }),
                limit: Some(10),
                ..ritornel_contract::HeardListParams::default()
            },
            today,
        )
        .unwrap();
    let comp_song_row = &comp_song_page.songs[0];

    eprintln!(
        "response sizes (JSON bytes; transport MAX_MESSAGE_BYTES = 1,048,576; quarter = 262,144):\n\
         (a) spans at maximum permitted range:\n\
           legacy history.stream:    {} months, {} layers, {} bytes\n\
           366d by=day plain:        {} buckets, {} bytes\n\
           366d by=day cohorts:      {} buckets, {} series, {} layer cells, {} bytes\n\
           all  by=month plain:      {} buckets, {} bytes\n\
           all  by=month cohorts:    {} buckets, {} series, {} layer cells, {} bytes\n\
           all  by=year plain:       {} buckets, {} bytes\n\
           all  by=year cohorts:     {} buckets, {} series, {} layer cells, {} bytes\n\
           all  by=hour plain:       {} buckets, {} bytes\n\
           all  by=hour cohorts:     {} buckets, {} series, {} layer cells, {} bytes\n\
           64d  by=day_hour plain:   {} buckets, {} bytes\n\
           64d  by=day_hour cohorts: {} buckets, {} series, {} layer cells, {} bytes\n\
           31d  by=day_hour plain:   {} buckets, {} bytes\n\
           31d  by=day_hour cohorts: {} buckets, {} series, {} layer cells, {} bytes\n\
         (b) explicit artist/album layers:\n\
           heavy bound artist   366d by=day:   {} buckets, {} series, {} layer cells, {} bytes\n\
           heavy bound artist   all  by=month: {} buckets, {} series, {} layer cells, {} bytes\n\
           heavy unbound artist 366d by=day:   {} buckets, {} series, {} layer cells, {} bytes\n\
           heavy unbound artist all  by=month: {} buckets, {} series, {} layer cells, {} bytes\n\
           heavy bound album    366d by=day:   {} buckets, {} series, {} layer cells, {} bytes\n\
           heavy bound album    all  by=month: {} buckets, {} series, {} layer cells, {} bytes\n\
           50-album artist/365d by=day:        {} buckets, {} series, {} layer cells, {} bytes\n\
           60-song boxset/200d  by=day:        {} buckets, {} series, {} layer cells, {} bytes\n\
         (c) songs with many album appearances:\n\
           250k fixture songs(100):  {} bytes; songs(250): {} bytes; songs(500): {} bytes\n\
           250k fixture max albums/song: {}, max HeardSong row: {} bytes\n\
           50-album song row: {} albums (albumCount={:?}), {} bytes",
        stream_resp.months,
        stream_resp.layers.len(),
        json_len(&stream_resp),
        year_day_plain.buckets.len(),
        json_len(&year_day_plain),
        year_day_cohorts.buckets.len(),
        year_day_cohorts.series.len(),
        layer_cells(&year_day_cohorts),
        json_len(&year_day_cohorts),
        all_month_plain.buckets.len(),
        json_len(&all_month_plain),
        all_month_cohorts.buckets.len(),
        all_month_cohorts.series.len(),
        layer_cells(&all_month_cohorts),
        json_len(&all_month_cohorts),
        all_year_plain.buckets.len(),
        json_len(&all_year_plain),
        all_year_cohorts.buckets.len(),
        all_year_cohorts.series.len(),
        layer_cells(&all_year_cohorts),
        json_len(&all_year_cohorts),
        all_hour_plain.buckets.len(),
        json_len(&all_hour_plain),
        all_hour_cohorts.buckets.len(),
        all_hour_cohorts.series.len(),
        layer_cells(&all_hour_cohorts),
        json_len(&all_hour_cohorts),
        dh64_plain.buckets.len(),
        json_len(&dh64_plain),
        dh64_cohorts.buckets.len(),
        dh64_cohorts.series.len(),
        layer_cells(&dh64_cohorts),
        json_len(&dh64_cohorts),
        dh31_plain.buckets.len(),
        json_len(&dh31_plain),
        dh31_cohorts.buckets.len(),
        dh31_cohorts.series.len(),
        layer_cells(&dh31_cohorts),
        json_len(&dh31_cohorts),
        bound_art_day.buckets.len(),
        bound_art_day.series.len(),
        layer_cells(&bound_art_day),
        json_len(&bound_art_day),
        bound_art_month.buckets.len(),
        bound_art_month.series.len(),
        layer_cells(&bound_art_month),
        json_len(&bound_art_month),
        unbound_art_day.buckets.len(),
        unbound_art_day.series.len(),
        layer_cells(&unbound_art_day),
        json_len(&unbound_art_day),
        unbound_art_month.buckets.len(),
        unbound_art_month.series.len(),
        layer_cells(&unbound_art_month),
        json_len(&unbound_art_month),
        bound_alb_day.buckets.len(),
        bound_alb_day.series.len(),
        layer_cells(&bound_alb_day),
        json_len(&bound_alb_day),
        bound_alb_month.buckets.len(),
        bound_alb_month.series.len(),
        layer_cells(&bound_alb_month),
        json_len(&bound_alb_month),
        prolific_art_day.buckets.len(),
        prolific_art_day.series.len(),
        layer_cells(&prolific_art_day),
        json_len(&prolific_art_day),
        boxset_alb_day.buckets.len(),
        boxset_alb_day.series.len(),
        layer_cells(&boxset_alb_day),
        json_len(&boxset_alb_day),
        json_len(&songs_100),
        json_len(&songs_250),
        json_len(&songs_500),
        max_albs,
        max_song_bytes,
        comp_song_row.albums.len(),
        comp_song_row.album_count,
        json_len(comp_song_row),
    );
    assert_eq!(comp_song_row.albums.len(), 10);
    assert_eq!(comp_song_row.album_count, Some(50));
    assert_eq!(prolific_art_day.buckets.len(), 365);
    assert_eq!(boxset_alb_day.buckets.len(), 200);

    // Every span shape at its maximum permitted request stays strictly below a
    // quarter of MAX_MESSAGE_BYTES (262,144 B) so future fields cannot silently
    // push a response near the 1 MiB transport ceiling.
    for (label, bytes) in [
        ("366d by=day plain", json_len(&year_day_plain)),
        ("366d by=day cohorts", json_len(&year_day_cohorts)),
        ("all by=month plain", json_len(&all_month_plain)),
        ("all by=month cohorts", json_len(&all_month_cohorts)),
        ("all by=year plain", json_len(&all_year_plain)),
        ("all by=year cohorts", json_len(&all_year_cohorts)),
        ("all by=hour plain", json_len(&all_hour_plain)),
        ("all by=hour cohorts", json_len(&all_hour_cohorts)),
        ("64d by=day_hour plain", json_len(&dh64_plain)),
        ("64d by=day_hour cohorts", json_len(&dh64_cohorts)),
        ("heavy bound artist 366d by=day", json_len(&bound_art_day)),
        (
            "heavy bound artist all by=month",
            json_len(&bound_art_month),
        ),
        (
            "heavy unbound artist 366d by=day",
            json_len(&unbound_art_day),
        ),
        (
            "heavy unbound artist all by=month",
            json_len(&unbound_art_month),
        ),
        ("heavy bound album 366d by=day", json_len(&bound_alb_day)),
        ("heavy bound album all by=month", json_len(&bound_alb_month)),
        ("50-album artist/365d by=day", json_len(&prolific_art_day)),
        ("60-song boxset/200d by=day", json_len(&boxset_alb_day)),
        ("250k songs(250)", json_len(&songs_250)),
        ("50-album song row", json_len(comp_song_row)),
    ] {
        assert!(
            bytes < QUARTER_MAX_MESSAGE_BYTES,
            "{label}: {bytes} bytes reached or exceeded quarter MAX_MESSAGE_BYTES \
             ({QUARTER_MAX_MESSAGE_BYTES})"
        );
    }
    // `songs(500)` at the 500-row ceiling measures ~317 KiB (30.2% of 1 MiB on
    // this fixture), above 25% but well below half of MAX_MESSAGE_BYTES.
    assert!(
        json_len(&songs_500) < MAX_MESSAGE_BYTES / 2,
        "250k songs(500): {} bytes exceeded half MAX_MESSAGE_BYTES",
        json_len(&songs_500),
    );

    // The reads older than contract 20, at their most. No page of this history
    // stops short; `answers` tests those that do.
    let most = ritornel_contract::HeardListParams {
        limit: Some(ritornel_contract::MAX_HEARD),
        ..ritornel_contract::HeardListParams::default()
    };
    let history = store.history();
    let artists = history
        .heard_artists(listener, most.clone(), today)
        .unwrap();
    let albums = history.heard_albums(listener, most, today).unwrap();
    let recent = history.recent_plays(listener, ritornel_contract::MAX_PLAYS, None);
    let recent = crate::recent_answer(recent.unwrap(), 500, 0).unwrap();
    let day = history.plays_on_this_day(listener, 1114, NOW).unwrap();
    let day: Vec<ritornel_contract::Play> = day.into_iter().map(Into::into).collect();
    assert_eq!((artists.artists.len(), albums.albums.len()), (1_000, 1_000));
    assert_eq!(recent.plays.len(), 500);
    eprintln!(
        "(d) lists at their most: artists(1000) {} bytes; albums(1000) {} bytes; \
         recent(500) {} bytes; onThisDay {} plays, {} bytes",
        json_len(&artists),
        json_len(&albums),
        json_len(&recent),
        day.len(),
        json_len(&day),
    );
    for bytes in [json_len(&artists), json_len(&albums), json_len(&recent)] {
        assert!(bytes < MAX_MESSAGE_BYTES, "{bytes}");
    }
}
