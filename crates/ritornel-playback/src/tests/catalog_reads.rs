//! What a play reads from the library: a release's tracks, a folder's and a
//! track's copies, through merges, and how much of the library that takes.

use std::sync::Arc;

use ritornel_store::{Id, InvalidationSet, LibraryStore, ServerIdentity, WriteRequest, WriteScope};
use rusqlite::{Connection, Params, StatementStatus};

use super::{T0, id};
use crate::catalog::{COPIES_SQL, FOLDER_SQL, release_sql};
use crate::testing::{CountingEntropy, FixedClock};
use crate::{ServerStore, folder_tracks, ranked_copies, release_tracks};

/// The public ID of the row `row`, whatever kind it is.
fn public(row: i64) -> Id {
    Id::from_bytes(format!("{row:016}").into_bytes().try_into().unwrap())
}

/// The rows of a list of public IDs.
fn rows(ids: impl IntoIterator<Item = Id>) -> Vec<i64> {
    ids.into_iter()
        .map(|id| std::str::from_utf8(id.as_bytes()).unwrap().parse().unwrap())
        .collect()
}

/// A write of invented rows, each named by the row ID the test gives it.
struct Shelf<'a>(&'a Connection);

impl Shelf<'_> {
    fn sql(&self, sql: &str) {
        self.0.execute_batch(sql).unwrap_or_else(|error| {
            panic!("{error}: {sql}");
        });
    }

    fn entity(&self, row: i64, kind: &str) {
        self.sql(&format!(
            "INSERT INTO entity (id, kind, public_uuid, rev)
             VALUES ({row}, '{kind}', CAST(printf('%016d', {row}) AS BLOB), 1)"
        ));
    }

    /// A release, in a group of its own.
    fn release(&self, row: i64) {
        let group = row + 100_000;
        self.entity(group, "release_group");
        self.entity(row, "release");
        self.sql(&format!(
            "INSERT INTO release_group (id, public_uuid, rev)
             SELECT id, public_uuid, 1 FROM entity WHERE id = {group};
             INSERT INTO release (id, public_uuid, release_group_id, rev)
             SELECT id, public_uuid, {group}, 1 FROM entity WHERE id = {row}"
        ));
    }

    /// A track on `release` at this disc and number, SQL text each, with a
    /// recording of its own.
    fn track(&self, row: i64, release: &str, disc: &str, number: &str) {
        let recording = row + 200_000;
        self.entity(recording, "recording");
        self.entity(row, "track");
        self.sql(&format!(
            "INSERT INTO recording (id, public_uuid, rev)
             SELECT id, public_uuid, 1 FROM entity WHERE id = {recording};
             INSERT INTO track (id, public_uuid, recording_id, release_id,
                                display_disc_number, display_track_number, rev)
             SELECT id, public_uuid, {recording}, {release}, {disc}, {number}, 1
             FROM entity WHERE id = {row}"
        ));
    }

    /// A lossless file of `track` in the items source `source`.
    fn file_in(&self, source: i64, row: i64, track: i64, path: &str) {
        self.sql(&format!(
            "INSERT INTO audio_asset (id, public_uuid, hash_scheme, audio_hash, codec,
                                      sample_rate_hz, channel_layout, bit_depth, lossless,
                                      duration_ms, rev)
             VALUES ({row}, randomblob(16), 1, randomblob(32), 'flac', 44100, 'stereo', 16, 1,
                     1000, 1);
             INSERT INTO source_item (id, public_uuid, source_id, item_kind, provider_key,
                                      size_bytes, mtime_ms, first_seen_at_ms, rev)
             VALUES ({row}, CAST(printf('%016d', {row}) AS BLOB), {source}, 'file', '{path}',
                     1000, 0, 0, 1);
             INSERT INTO source_item_revision (id, source_item_id, revision_number, payload_hash,
                                               payload_zstd, audio_asset_id, observed_at_ms, rev)
             VALUES ({row}, {row}, 1, randomblob(32), x'00', {row}, 0, 1);
             UPDATE source_item SET current_revision_id = {row} WHERE id = {row};
             INSERT INTO placement (source_item_id, recording_id, track_id, method, rev)
             VALUES ({row}, {track} + 200000, {track}, 'new', 1)"
        ));
    }

    fn file(&self, row: i64, track: i64, path: &str) {
        self.file_in(2, row, track, path);
    }

    /// `row` was merged into `successor`.
    fn merged(&self, row: i64, successor: i64) {
        self.sql(&format!(
            "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
             SELECT id, kind, {successor}, 1 FROM entity WHERE id = {row}"
        ));
    }
}

/// A library in memory with the root `music` on its server, and what `fill`
/// puts in it.
fn library(fill: impl Fn(&Shelf<'_>) + Send + 'static) -> (LibraryStore, ServerIdentity) {
    let clock = Arc::new(FixedClock::at(T0));
    let entropy = Arc::new(CountingEntropy::default());
    let server = ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let (identity, _) = server.ensure_identity("desk").unwrap();
    let request = |method| WriteRequest {
        method,
        command: None,
        client: None,
    };
    let (library, _) = LibraryStore::create_in_memory(
        &identity,
        request("library.create"),
        |_| String::new(),
        clock,
        entropy,
    )
    .unwrap();
    write(&library, move |shelf| {
        shelf.sql(
            "INSERT INTO source (id, role, public_uuid, server_id, name, kind, created_at_ms, rev)
             VALUES (1, 'root', randomblob(16), (SELECT id FROM server), 'music', 'master', 0, 1);
             INSERT INTO source (id, role, public_uuid, kind, name, root_id, created_at_ms, rev)
             VALUES (2, 'items', randomblob(16), 'folder', 'music', 1, 0, 1)",
        );
        fill(shelf);
    });
    (library, identity)
}

fn write(library: &LibraryStore, work: impl FnOnce(&Shelf<'_>) + Send + 'static) {
    let request = WriteRequest {
        method: "test.catalog",
        command: None,
        client: None,
    };
    library
        .write(
            request.scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                work(&Shelf(write.connection()));
                Ok(String::new())
            },
        )
        .unwrap();
}

fn album(library: &LibraryStore, release: i64) -> Option<Vec<i64>> {
    let tracks = release_tracks(library, public(release)).unwrap()?;
    Some(rows(tracks.into_iter().map(|track| track.appearance)))
}

fn copies(library: &LibraryStore, track: i64, server: Id) -> Vec<i64> {
    let ranked = ranked_copies(library, public(track), server).unwrap();
    rows(ranked.into_iter().map(|(_, copy)| copy.source_item()))
}

#[test]
fn release_plays_its_own_and_merged_tracks_in_album_order() {
    let (library, _) = library(|shelf| {
        for release in 1..=5 {
            shelf.release(release);
        }
        shelf.merged(2, 1);
        shelf.merged(3, 1);
        shelf.merged(4, 1);
        // Row order and album order disagree, and so do the releases' rows.
        shelf.track(20, "1", "2", "1");
        shelf.track(21, "3", "1", "2");
        shelf.track(22, "2", "1", "2");
        shelf.track(23, "1", "1", "2");
        shelf.track(24, "1", "NULL", "NULL");
        shelf.track(25, "2", "NULL", "1");
        shelf.track(26, "1", "1", "1");
        // Merged away, reached by no live file, offline, and elsewhere.
        shelf.track(27, "1", "1", "3");
        shelf.merged(27, 26);
        shelf.track(28, "1", "1", "4");
        shelf.track(29, "1", "1", "5");
        shelf.track(30, "4", "1", "1");
        shelf.track(31, "5", "1", "1");
        shelf.track(32, "NULL", "1", "1");
        for track in 20..=32 {
            shelf.file(track, track, &format!("{track}.flac"));
        }
        shelf.sql(
            "UPDATE source_item SET retired_at_ms = 1 WHERE id = 28;
             UPDATE source_item SET missing_since_ms = 1 WHERE id = 29",
        );
    });
    for release in 1..=4 {
        let whole = vec![26, 30, 21, 22, 23, 29, 20, 25, 24];
        assert_eq!(album(&library, release), Some(whole), "{release}");
    }
    assert_eq!(album(&library, 5), Some(vec![31]));
    assert_eq!(album(&library, 6), None);
}

#[test]
fn copies_of_merged_tracks_rank_together() {
    let (library, identity) = library(|shelf| {
        shelf.sql(
            "INSERT INTO server (id, public_uuid, name, created_at_ms, rev)
             VALUES (9, x'99999999999999999999999999999999', 'attic', 0, 1);
             INSERT INTO source (id, role, public_uuid, server_id, name, kind, created_at_ms, rev)
             VALUES (3, 'root', randomblob(16), 9, 'music', 'master', 0, 1),
                    (4, 'root', randomblob(16), (SELECT server_id FROM source WHERE id = 1),
                     'made', 'cache', 0, 1);
             INSERT INTO source (id, role, public_uuid, kind, name, root_id, created_at_ms, rev)
             VALUES (5, 'items', randomblob(16), 'folder', 'attic', 3, 0, 1),
                    (6, 'items', randomblob(16), 'folder', 'made', 4, 0, 1)",
        );
        for track in 20..=24 {
            shelf.track(track, "NULL", "NULL", "NULL");
        }
        shelf.merged(21, 20);
        shelf.merged(22, 20);
        shelf.merged(23, 20);
        for (row, track) in [
            (50, 22),
            (51, 20),
            (52, 21),
            (53, 20),
            (54, 20),
            (55, 21),
            (56, 23),
            (57, 24),
        ] {
            shelf.file(row, track, &format!("{row}.flac"));
        }
        shelf.file_in(5, 58, 20, "attic.flac");
        shelf.file_in(6, 59, 20, "made.flac");
        shelf.sql(
            "UPDATE audio_asset SET sample_rate_hz = 96000, bit_depth = 24 WHERE id = 52;
             UPDATE audio_asset SET codec = 'mp3', lossless = 0, bitrate_kbps = 320 WHERE id = 50;
             UPDATE source_item SET retired_at_ms = 1 WHERE id = 54;
             UPDATE source_item SET missing_since_ms = 1 WHERE id = 55",
        );
    });
    let server = identity.server_id;
    for track in 20..=23 {
        assert_eq!(copies(&library, track, server), [52, 51, 53, 56, 50]);
    }
    assert_eq!(copies(&library, 24, server), [57]);
    // What the scan stored of them cannot be read: the audio's own length does.
    let (_, copy) = ranked_copies(&library, public(24), server)
        .unwrap()
        .remove(0);
    assert_eq!(copy.duration_ms(), 1_000);
    assert_eq!(copies(&library, 25, server), [0_i64; 0]);
    assert_eq!(copies(&library, 20, id(0x99)), [58]);
}

#[test]
fn folder_plays_only_the_files_under_its_exact_name() {
    let (library, identity) = library(|shelf| {
        shelf.release(1);
        shelf.release(2);
        let files = [
            // One name begins another, on either side of the slash.
            (20, "NULL", "NULL", "Moss"),
            (21, "NULL", "NULL", "Moss!/a.flac"),
            (22, "NULL", "NULL", "Moss (Live)/a.flac"),
            (23, "NULL", "NULL", "Moss.flac"),
            (24, "1", "2", "Moss/Album/a.flac"),
            (25, "1", "1", "Moss/Album/b.flac"),
            (26, "NULL", "NULL", "Moss/Aa.flac"),
            (27, "2", "1", "Moss/Album 2/a.flac"),
            (28, "NULL", "NULL", "Moss0/a.flac"),
            (29, "NULL", "NULL", "Mossy/a.flac"),
            // What SQL would match by pattern, and text past ASCII.
            (30, "NULL", "NULL", "100%/a.flac"),
            (31, "NULL", "NULL", "100 percent/a.flac"),
            (32, "NULL", "NULL", "a_b/a.flac"),
            (33, "NULL", "NULL", "axb/a.flac"),
            (34, "NULL", "NULL", "Ünï/ß.flac"),
            (35, "NULL", "NULL", "Ünïx/ß.flac"),
            (36, "NULL", "NULL", "\u{1d11e}/a.flac"),
            // Retired, offline, and merged into another folder's track.
            (37, "NULL", "NULL", "odd/a.flac"),
            (38, "NULL", "NULL", "odd/b.flac"),
            (39, "NULL", "NULL", "odd/c.flac"),
        ];
        for (row, release, number, path) in files {
            shelf.track(row, release, "1", number);
            shelf.file(row, row, path);
        }
        shelf.merged(39, 34);
        // A second file of a track, which comes first by path, not by row.
        shelf.file(60, 26, "Moss/A.flac");
        shelf.sql(
            "UPDATE source_item SET retired_at_ms = 1 WHERE id = 37;
             UPDATE source_item SET missing_since_ms = 1 WHERE id = 38",
        );
    });
    let under = |prefix: &str| {
        let tracks = folder_tracks(&library, "music", prefix, identity.server_id).unwrap();
        rows(tracks.into_iter().map(|track| track.appearance))
    };
    // An album stands where its first file does.
    assert_eq!(under("Moss"), [20, 26, 27, 25, 24]);
    assert_eq!(under("/Moss/Album/"), [25, 24]);
    assert_eq!(under("Moss/Album/a.flac"), [24]);
    assert_eq!(under("Mos"), [0_i64; 0]);
    assert_eq!(under("100%"), [30]);
    assert_eq!(under("a_b"), [32]);
    assert_eq!(under("Ünï"), [34]);
    assert_eq!(under("\u{1d11e}"), [36]);
    assert_eq!(under("odd"), [38, 34]);
    assert_eq!(
        under(""),
        [
            31, 30, 20, 22, 21, 23, 26, 27, 25, 24, 28, 29, 32, 33, 38, 34, 35, 36
        ]
    );
}

#[test]
fn folder_places_track_at_its_first_file_by_path() {
    let (library, identity) = library(|shelf| {
        for (track, path) in [(20, "F/m.flac"), (21, "F/z.flac")] {
            shelf.track(track, "NULL", "NULL", "NULL");
            shelf.file(track, track, path);
        }
        shelf.file(60, 21, "F/a.flac");
        // Files not bound yet, so that by its statistics SQLite would rather
        // start from the bindings, which are not in the order of their paths.
        for row in 100..130 {
            shelf.file(row, 20, &format!("new/{row}.flac"));
        }
        shelf.sql("DELETE FROM placement WHERE source_item_id >= 100; ANALYZE");
    });
    let tracks = folder_tracks(&library, "music", "F", identity.server_id).unwrap();
    let order = rows(tracks.into_iter().map(|track| track.appearance));
    assert_eq!(order, [21, 20]);
}

/// The steps SQLite takes to answer `sql` in full.
fn steps(library: &LibraryStore, sql: &str, params: impl Params) -> i32 {
    let read = |connection: &Connection| {
        let mut statement = connection.prepare(sql)?;
        let found = statement.query_map(params, |_| Ok(()))?.count();
        assert_eq!(found, 1, "{sql}");
        Ok(statement.get_status(StatementStatus::VmStep))
    };
    library.read(read).unwrap()
}

#[test]
fn reads_of_one_album_do_not_grow_with_the_library() {
    let of_size = |albums: i64| {
        library(move |shelf| {
            for release in 1..=albums {
                shelf.release(release);
                let track = 50_000 + release;
                shelf.track(track, &release.to_string(), "1", "1");
                shelf.file(track, track, &format!("{release:04}/a.flac"));
            }
        })
    };
    let (small, large) = (of_size(10), of_size(500));
    for analyzed in [false, true] {
        let cost = |(library, identity): &(LibraryStore, ServerIdentity)| {
            if analyzed {
                write(library, |shelf| shelf.sql("ANALYZE"));
            }
            let (track, server) = (public(50_007), identity.server_id);
            let folder = ("music", server.as_bytes(), "0007", "0007/", "00070");
            [
                steps(library, &release_sql(), [7]),
                steps(library, COPIES_SQL, (track.as_bytes(), server.as_bytes())),
                steps(library, FOLDER_SQL, folder),
            ]
        };
        let (few, many) = (cost(&small), cost(&large));
        for ((read, few), many) in ["release", "copies", "folder"].iter().zip(few).zip(many) {
            assert!(
                few > 0 && many < few * 2,
                "{read}, analyzed {analyzed}: {few} steps of 10 albums, {many} of 500"
            );
        }
    }
}
