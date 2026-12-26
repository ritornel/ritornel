//! The schema snapshots in `schema/` at the repository root: what applying
//! every migration to an empty database produces. A test here fails when a
//! snapshot and the migrations disagree, so CI catches a schema that changed
//! without anyone looking at the result.
//!
//! To write the snapshots again after adding a migration: `mise run schema`.

use std::path::{Path, PathBuf};

use rusqlite::Connection;

use crate::migrate::{self, Migration};
use crate::testing::FixedClock;

/// The environment variable that makes the test write the snapshot instead
/// of comparing it.
const BLESS: &str = "RITORNEL_BLESS";

/// The schema of a database that has had `migrations` applied, as text.
///
/// It is every `CREATE` statement exactly as SQLite keeps it, in the order
/// the objects were created. That order and that text depend only on the
/// migrations, so two runs give the same bytes. Comments inside a statement
/// are kept; comments between statements are not, because SQLite does not
/// keep them.
///
/// Above the statements is the ledger: each migration with the checksum the
/// runner recorded for it. A migration can be edited without changing the
/// schema, by a comment for one, and every database it was applied to would
/// then be refused. The checksum makes that edit fail the test too.
fn dump(database: &str, migrations: &[Migration]) -> String {
    let mut connection = Connection::open_in_memory().unwrap();
    migrate::run(&mut connection, migrations, &FixedClock::at(0)).unwrap();
    let column = |sql: &str| -> Vec<String> {
        connection
            .prepare(sql)
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };

    let mut text = format!(
        "-- {database}: the schema after every migration, as SQLite keeps it.\n\
         -- Generated from crates/ritornel-store/migrations. Do not edit it: change the\n\
         -- schema with a new migration, then run `mise run schema`.\n\
         --\n\
         -- Migrations, each with the SHA-256 recorded when it is applied. A checksum\n\
         -- that changes here means a migration that has shipped was edited.\n"
    );
    for migration in
        column("SELECT name || '  ' || lower(hex(checksum)) FROM schema_migration ORDER BY version")
    {
        text.push_str(&format!("--   {migration}\n"));
    }
    for statement in column("SELECT sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY rowid") {
        text.push('\n');
        text.push_str(&statement);
        text.push_str(";\n");
    }
    text
}

fn check(file: &str, database: &str, migrations: &[Migration]) {
    let package =
        std::env::var_os("CARGO_MANIFEST_DIR").expect("run snapshots with Cargo or nextest");
    let path = PathBuf::from(package).join("../../schema").join(file);
    let produced = dump(database, migrations);
    if std::env::var_os(BLESS).is_some() {
        std::fs::write(&path, &produced).unwrap();
        return;
    }
    let committed = std::fs::read_to_string(&path).unwrap_or_default();
    if committed != produced {
        let line = committed
            .lines()
            .zip(produced.lines())
            .position(|(committed, produced)| committed != produced)
            .unwrap_or_else(|| committed.lines().count().min(produced.lines().count()));
        panic!(
            "schema/{file} is not what the migrations produce; they first differ at line {}.\n\
             If the migrations are right, run `mise run schema` and commit the result.",
            line + 1
        );
    }
}

#[test]
fn server_schema_matches_the_committed_snapshot() {
    check("server.sql", "server.db", migrate::SERVER);
}

#[test]
fn library_schema_matches_the_committed_snapshot() {
    check("library.sql", "library.db", migrate::LIBRARY);
}

/// A library after every migration.
fn library() -> Connection {
    let mut connection = Connection::open_in_memory().unwrap();
    migrate::run(&mut connection, migrate::LIBRARY, &FixedClock::at(0)).unwrap();
    connection
}

fn names(connection: &Connection, sql: &str) -> Vec<String> {
    connection
        .prepare(sql)
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// The tables that do not carry the library revision they last changed at:
/// a `rev` column that is an integer and never null. The migration ledger
/// is written outside revisions. See
/// "Migrations" and "Testing" in docs/internals/server.md.
fn tables_without_rev(connection: &Connection) -> Vec<String> {
    names(
        connection,
        "SELECT t.name FROM pragma_table_list AS t
         WHERE t.schema = 'main' AND t.type = 'table' AND t.name NOT GLOB 'sqlite_*'
           AND t.name <> 'schema_migration'
           AND NOT EXISTS (
             SELECT 1 FROM pragma_table_info(t.name) AS c
             WHERE c.name = 'rev' AND c.type = 'INTEGER' AND (c.\"notnull\" = 1 OR c.pk = 1))
         ORDER BY t.name",
    )
}

#[test]
fn every_library_table_carries_the_revision_it_last_changed_at() {
    let library = library();
    assert_eq!(tables_without_rev(&library), Vec::<String>::new());

    // The other exemption is the text search index. It is a virtual table,
    // so it and the tables FTS5 keeps for it are not tables to this check,
    // and nothing else may be exempt that way.
    assert_eq!(
        names(
            &library,
            "SELECT name FROM pragma_table_list WHERE schema = 'main' AND type = 'virtual'"
        ),
        ["search_text"]
    );
    assert_eq!(
        names(
            &library,
            "SELECT name FROM pragma_table_list
             WHERE schema = 'main' AND type NOT IN ('table', 'view', 'virtual')
               AND name NOT LIKE 'search\\_text\\_%' ESCAPE '\\'"
        ),
        Vec::<String>::new()
    );
}

#[test]
fn a_library_table_without_the_revision_column_is_caught() {
    let library = library();
    library
        .execute_batch(
            "CREATE TABLE fixture_none (id INTEGER PRIMARY KEY, title TEXT NOT NULL) STRICT;
             CREATE TABLE fixture_nullable (id INTEGER PRIMARY KEY, rev INTEGER) STRICT;
             CREATE TABLE fixture_text (id INTEGER PRIMARY KEY, rev TEXT NOT NULL) STRICT;
             CREATE TABLE fixture_stamped (id INTEGER PRIMARY KEY, rev INTEGER NOT NULL) STRICT;",
        )
        .unwrap();
    assert_eq!(
        tables_without_rev(&library),
        ["fixture_none", "fixture_nullable", "fixture_text"]
    );
}

/// The search index needs FTS5 with the trigram tokenizer and its
/// `remove_diacritics` option. The migration would fail without them; this
/// says that the SQLite built in has them, and that they do what
/// "Large lists" in docs/internals/contract.md asks of search: a substring,
/// whatever its case and its accents.
#[test]
fn the_search_index_finds_a_substring_whatever_its_case_and_accents() {
    let library = library();
    library
        .execute(
            "INSERT INTO search_text (rowid, title, artist, album)
             VALUES (7, 'Señorita Über', 'Zoë Åström', 'An Invented Record')",
            [],
        )
        .unwrap();
    for (query, found) in [
        ("norita ub", 1),
        ("ZOE ASTROM", 1),
        ("artist : \"åström\"", 1),
        ("album : \"astrom\"", 0),
        ("vented rec", 1),
        ("no such song", 0),
    ] {
        let rows: Vec<i64> = library
            .prepare("SELECT rowid FROM search_text WHERE search_text MATCH ?1")
            .unwrap()
            .query_map([query], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rows.len(), found, "{query}");
        assert!(rows.iter().all(|row| *row == 7), "{query}");
    }
}

#[test]
fn replica_schema_matches_the_committed_snapshot() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(ritornel_store::REPLICA_SCHEMA).unwrap();
    let base_tables: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_schema
             WHERE type = 'table'
               AND name NOT GLOB 'sqlite_*'
               AND name NOT GLOB 'search_text*'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(base_tables, 17);
    let views: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type = 'view'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(views, 0);
    assert_eq!(tables_without_rev(&conn), vec!["artist_image", "listener"]);

    let path = Path::new("../../schema/replica.sql");
    let committed = std::fs::read_to_string(path).unwrap();
    assert_eq!(committed.trim(), ritornel_store::REPLICA_SCHEMA.trim());

    let tables: Vec<String> = conn
        .prepare(
            "SELECT name FROM sqlite_schema
             WHERE type = 'table' AND name NOT GLOB 'sqlite_*' AND name NOT GLOB 'search_text*'
             ORDER BY name",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        tables,
        vec![
            "album_play_totals",
            "artist",
            "artist_credit",
            "artist_credit_name",
            "artist_image",
            "artist_tile_shelf",
            "artwork_display",
            "entity",
            "entity_successor",
            "image",
            "library_meta",
            "listener",
            "listener_recording_state",
            "recording",
            "release",
            "release_group",
            "track",
        ]
    );
}

#[test]
fn every_durable_immutable_table_rejects_update_delete_and_replace_under_recursive_triggers() {
    use ritornel_store::rusqlite::OpenFlags;
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE;

    let mut srv = ritornel_store::sqlite::Location::memory()
        .open(flags)
        .unwrap();
    assert_eq!(
        srv.query_row("PRAGMA recursive_triggers", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    migrate::run(&mut srv, migrate::SERVER, &FixedClock::at(0)).unwrap();

    let mut lib = ritornel_store::sqlite::Location::memory()
        .open(flags)
        .unwrap();
    assert_eq!(
        lib.query_row("PRAGMA recursive_triggers", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    migrate::run(&mut lib, migrate::LIBRARY, &FixedClock::at(0)).unwrap();

    // Minimal valid dependency graph across all 14 library durable_immutable tables.
    lib.execute_batch(
        "INSERT INTO library_revision (rev, committed_at_ms, method) VALUES (1, 100, 'test');
         INSERT INTO server (id, public_uuid, name, created_at_ms, rev)
           VALUES (1, randomblob(16), 'hub', 100, 1);
         INSERT INTO source (id, role, public_uuid, server_id, name, kind, created_at_ms, rev)
           VALUES (1, 'root', randomblob(16), 1, 'root', 'master', 100, 1);
         INSERT INTO source_item
           (id, public_uuid, source_id, item_kind, provider_key, first_seen_at_ms, rev)
           VALUES (1, randomblob(16), 1, 'file', 'a.flac', 100, 1);
         INSERT INTO source_item_revision
           (id, source_item_id, revision_number, observed_at_ms, payload_hash, payload_zstd, rev)
           VALUES (1, 1, 1, 100, zeroblob(32), X'28B52FFD', 1);
         INSERT INTO lookup_response
           (id, catalog, request_kind, request_key, includes, status, body_zstd, body_hash,
            received_at_ms, rev)
           VALUES (1, 'musicbrainz', 'release', 'k', '', 200, X'28B52FFD', zeroblob(32), 100, 1);
         INSERT INTO entity (id, kind, public_uuid, rev) VALUES (1, 'recording', randomblob(16), 1);
         INSERT INTO entity (id, kind, public_uuid, rev) VALUES (2, 'track', randomblob(16), 1);
         INSERT INTO entity_origin_memory (entity_id, source_item_id, rev) VALUES (1, 1, 1);
         INSERT INTO curation_decision
           (id, public_uuid, kind, decision_origin, record, decided_at_ms, rev)
           VALUES (1, randomblob(16), 'metadata_edit', 'rule', '{}', 100, 1);
         INSERT INTO listener (id, public_uuid, name, zone_periods_json, rev)
           VALUES (1, randomblob(16), 'me', '[]', 1);
         INSERT INTO history_endpoint
           (id, public_uuid, kind, server_id, name, player_uuid, rev)
           VALUES (1, randomblob(16), 'player', 1, 'p', randomblob(16), 1),
                  (2, randomblob(16), 'device_log', 1, 'd', NULL, 1),
                  (3, randomblob(16), 'device_counter', 1, 'z', NULL, 1);
         INSERT INTO history_observation
           (id, public_uuid, endpoint_id, external_key, kind, source_item_id, listener_id,
            captured_at_ms, received_at_ms, zone_basis, played_at_ms, record_version, record,
            ingested_at_revision, rev)
           VALUES (1, randomblob(16), 1, X'01', 'capture', 1, 1, 100, 100, 'none', 100, 1, '{}',
                   1, 1);
         INSERT INTO history_observation
           (id, public_uuid, endpoint_id, external_key, kind, source_item_id, listener_id,
            captured_at_ms, received_at_ms, zone_basis, played_at_ms, record_version, record,
            ingested_at_revision, rev)
           VALUES (2, randomblob(16), 1, X'02', 'adjustment', NULL, 1, 100, 100, 'none', NULL, 1,
                   '{}', 1, 1);
         INSERT INTO history_observation
           (id, public_uuid, endpoint_id, external_key, kind, source_item_id, listener_id,
            captured_at_ms, received_at_ms, zone_basis, played_at_ms, record_version, record,
            ingested_at_revision, rev)
           VALUES (3, randomblob(16), 1, X'03', 'stream_import', 1, 1, 100, 100, 'none', 100, 1,
                   '{}', 1, 1);
         INSERT INTO history_observation_raw
           (observation_id, raw_zstd, rev) VALUES (1, X'28B52FFD', 1);
         INSERT INTO history_adjustment
           (observation_id, verb, rev) VALUES (2, 'exclude', 1);
         INSERT INTO history_adjustment_target
           (adjustment_id, target_observation_id, rev) VALUES (2, 1, 1);
         INSERT INTO import_run
           (id, public_uuid, endpoint_id, applied_by_server_id, reader, records_hash,
            streams, new_streams, state, applied_at_ms, created_at_ms, rev)
           VALUES (1, randomblob(16), 1, 1, 'ritornelctl', zeroblob(32), 1, 1, 'applied',
                   100, 100, 1);
         INSERT INTO import_run_stream
           (run_id, observation_id, rev) VALUES (1, 3, 1);
         INSERT INTO recording (id, public_uuid, rev) VALUES (1, randomblob(16), 1);
         INSERT INTO track (id, public_uuid, recording_id, rev)
           VALUES (2, randomblob(16), 1, 1);
         INSERT INTO listener_rating
           (id, listener_id, recording_id, kind, value, cleared, actor_kind, rated_at_ms, rev)
           VALUES (1, 1, 1, 'rating', 80, 0, 'person', 100, 1);
         INSERT INTO device
           (id, public_uuid, kind, family, removable, name, setup, endpoint_id, format_json,
            id3v1, layout, music_root, when_full, on_connect, read_plays, scrobble_plays,
            log_clock, created_at_ms, rev)
           VALUES (1, randomblob(16), 'portable', 'rockbox', 1, 'ipod', 'new', 2, '{}',
                   0, 'by_album', 'Music', 'ask', 'nothing', 0, 0, 'utc', 100, 1),
                  (2, randomblob(16), 'portable', 'zune', 1, 'zune', 'new', 3, '{}',
                   0, 'by_album', 'Music', 'ask', 'nothing', 0, 0, NULL, 100, 1);
         INSERT INTO device_epoch
           (id, device_id, number, root_uuid, started_at_ms, rev)
           VALUES (1, 1, 1, randomblob(16), 100, 1), (2, 2, 1, randomblob(16), 100, 1);
         INSERT INTO device_read
           (id, kind, endpoint_id, read_group_uuid, segment_ordinal, log_name, generation,
            file_hash, file_bytes, read_at_ms, host_server_id, rev)
           VALUES (1, 'device_log', 2, randomblob(16), 0, 'scrobble.log', 1, zeroblob(32), 10,
                   100, 1, 1);
         INSERT INTO device_object
           (id, device_id, epoch_id, track_id, source_item_id, source_revision_id,
            object_key, projection_key, size_bytes, sampled_hash, file_hash,
            written_at_ms, rev)
           VALUES (1, 1, 1, 2, 1, 1, 'a.flac', zeroblob(32), 100, zeroblob(32), zeroblob(32),
                   100, 1),
                  (2, 2, 2, 2, 1, 1, 'a.wma', zeroblob(32), 100, zeroblob(32), zeroblob(32),
                   100, 1);
         INSERT INTO device_counter_snapshot
           (id, endpoint_id, read_id, device_object_id, object_key, kind, taken_at_ms,
            play_count, raw_device_rating, rev)
           VALUES (1, 3, NULL, 2, 'a.wma', 'written', 100, 1, 0, 1);",
    )
    .unwrap();

    let server_checks: [(&str, &str, &str, &str); 1] = [(
        "schema_migration",
        "UPDATE schema_migration SET name = 'x'",
        "DELETE FROM schema_migration",
        "INSERT OR REPLACE INTO schema_migration (version, name, applied_at_ms, checksum)
         VALUES (1, 'x', 0, zeroblob(32))",
    )];
    let library_checks: [(&str, &str, &str, &str); 14] = [
        (
            "schema_migration",
            "UPDATE schema_migration SET name = 'x'",
            "DELETE FROM schema_migration",
            "INSERT OR REPLACE INTO schema_migration (version, name, applied_at_ms, checksum)
             VALUES (1, 'x', 0, zeroblob(32))",
        ),
        (
            "source_item_revision",
            "UPDATE source_item_revision SET rev = 99 WHERE id = 1",
            "DELETE FROM source_item_revision WHERE id = 1",
            "INSERT OR REPLACE INTO source_item_revision
               (id, source_item_id, revision_number, observed_at_ms, payload_hash,
                payload_zstd, rev)
             VALUES (1, 1, 1, 200, zeroblob(32), X'28B52FFD', 99)",
        ),
        (
            "lookup_response",
            "UPDATE lookup_response SET rev = 99 WHERE id = 1",
            "DELETE FROM lookup_response WHERE id = 1",
            "INSERT OR REPLACE INTO lookup_response
               (id, catalog, request_kind, request_key, includes, status, body_zstd, body_hash,
                received_at_ms, rev)
             VALUES (1, 'musicbrainz', 'release', 'k', '', 200, X'28B52FFD',
                     zeroblob(32), 200, 99)",
        ),
        (
            "entity",
            "UPDATE entity SET rev = 99 WHERE id = 1",
            "DELETE FROM entity WHERE id = 1",
            "INSERT OR REPLACE INTO entity (id, kind, public_uuid, rev)
             VALUES (1, 'recording', randomblob(16), 99)",
        ),
        (
            "entity_origin_memory",
            "UPDATE entity_origin_memory SET rev = 99 WHERE entity_id = 1",
            "DELETE FROM entity_origin_memory WHERE entity_id = 1",
            "INSERT OR REPLACE INTO entity_origin_memory (entity_id, source_item_id, rev)
             VALUES (1, 1, 99)",
        ),
        (
            "curation_decision",
            "UPDATE curation_decision SET rev = 99 WHERE id = 1",
            "DELETE FROM curation_decision WHERE id = 1",
            "INSERT OR REPLACE INTO curation_decision
               (id, public_uuid, kind, decision_origin, record, decided_at_ms, rev)
             VALUES (1, randomblob(16), 'metadata_edit', 'rule', '{}', 200, 99)",
        ),
        (
            "history_observation",
            "UPDATE history_observation SET rev = 99 WHERE id = 1",
            "DELETE FROM history_observation WHERE id = 1",
            "INSERT OR REPLACE INTO history_observation
               (id, public_uuid, endpoint_id, external_key, kind, source_item_id, listener_id,
                captured_at_ms, received_at_ms, zone_basis, played_at_ms,
                record_version, record, ingested_at_revision, rev)
             VALUES (1, randomblob(16), 1, X'01', 'capture', 1, 1, 200, 200, 'none', 200, 1, '{}',
                     99, 99)",
        ),
        (
            "history_observation_raw",
            "UPDATE history_observation_raw SET rev = 99 WHERE observation_id = 1",
            "DELETE FROM history_observation_raw WHERE observation_id = 1",
            "INSERT OR REPLACE INTO history_observation_raw (observation_id, raw_zstd, rev)
             VALUES (1, X'28B52FFD', 99)",
        ),
        (
            "history_adjustment",
            "UPDATE history_adjustment SET rev = 99 WHERE observation_id = 2",
            "DELETE FROM history_adjustment WHERE observation_id = 2",
            "INSERT OR REPLACE INTO history_adjustment (observation_id, verb, rev)
             VALUES (2, 'exclude', 99)",
        ),
        (
            "history_adjustment_target",
            "UPDATE history_adjustment_target SET rev = 99 WHERE adjustment_id = 2",
            "DELETE FROM history_adjustment_target WHERE adjustment_id = 2",
            "INSERT OR REPLACE INTO history_adjustment_target
               (adjustment_id, target_observation_id, rev)
             VALUES (2, 1, 99)",
        ),
        (
            "import_run_stream",
            "UPDATE import_run_stream SET rev = 99 WHERE run_id = 1",
            "DELETE FROM import_run_stream WHERE run_id = 1",
            "INSERT OR REPLACE INTO import_run_stream (run_id, observation_id, rev)
             VALUES (1, 3, 99)",
        ),
        (
            "listener_rating",
            "UPDATE listener_rating SET rev = 99 WHERE id = 1",
            "DELETE FROM listener_rating WHERE id = 1",
            "INSERT OR REPLACE INTO listener_rating
               (id, listener_id, recording_id, kind, value, cleared, actor_kind, rated_at_ms, rev)
             VALUES (1, 1, 1, 'rating', 60, 0, 'person', 200, 99)",
        ),
        (
            "device_read",
            "UPDATE device_read SET rev = 99 WHERE id = 1",
            "DELETE FROM device_read WHERE id = 1",
            "INSERT OR REPLACE INTO device_read
               (id, kind, endpoint_id, read_group_uuid, segment_ordinal, log_name, generation,
                file_hash, file_bytes, read_at_ms, host_server_id, rev)
             VALUES (1, 'device_log', 2, randomblob(16), 0, 'scrobble.log', 1, zeroblob(32), 10,
                     200, 1, 99)",
        ),
        (
            "device_counter_snapshot",
            "UPDATE device_counter_snapshot SET rev = 99 WHERE id = 1",
            "DELETE FROM device_counter_snapshot WHERE id = 1",
            "INSERT OR REPLACE INTO device_counter_snapshot
               (id, endpoint_id, read_id, device_object_id, object_key, kind, taken_at_ms,
                play_count, raw_device_rating, rev)
             VALUES (1, 3, NULL, 2, 'a.wma', 'written', 200, 2, 0, 99)",
        ),
    ];

    let mut checked = 0usize;
    let assert_immutable = |scope: &str, table: &str, op: &str, res: rusqlite::Result<()>| {
        let msg = res
            .expect_err(&format!("{scope}.{table} {op} should fail"))
            .to_string();
        assert!(
            msg.contains("immutable") || msg.contains("append-only"),
            "{scope}.{table} {op} failed for unexpected reason: {msg}"
        );
    };
    for (table, upd, del, rep) in server_checks {
        for (op, sql) in [("UPDATE", upd), ("DELETE", del), ("REPLACE", rep)] {
            assert_immutable("server", table, op, srv.execute_batch(sql));
            checked += 1;
        }
    }
    for (table, upd, del, rep) in library_checks {
        for (op, sql) in [("UPDATE", upd), ("DELETE", del), ("REPLACE", rep)] {
            assert_immutable("library", table, op, lib.execute_batch(sql));
            checked += 1;
        }
    }
    assert_eq!(checked, 45);
}

fn seed_device_fixture(lib: &rusqlite::Connection) {
    lib.execute_batch("PRAGMA recursive_triggers = ON;")
        .unwrap();
    lib.execute_batch(
        "INSERT INTO library_revision (rev, committed_at_ms, method) VALUES (1, 100, 'test');
         INSERT INTO server (id, public_uuid, name, created_at_ms, rev)
           VALUES (1, randomblob(16), 'hub', 100, 1);
         INSERT INTO source (id, role, public_uuid, server_id, name, kind, created_at_ms, rev)
           VALUES (1, 'root', randomblob(16), 1, 'root', 'master', 100, 1);
         INSERT INTO source_item
           (id, public_uuid, source_id, item_kind, provider_key, first_seen_at_ms, rev)
           VALUES (1, randomblob(16), 1, 'file', 'a.flac', 100, 1),
                  (2, randomblob(16), 1, 'file', 'b.flac', 100, 1);
         INSERT INTO source_item_revision
           (id, source_item_id, revision_number, observed_at_ms, payload_hash, payload_zstd, rev)
           VALUES (1, 1, 1, 100, zeroblob(32), X'28B52FFD', 1);
         INSERT INTO listener (id, public_uuid, name, zone_periods_json, rev)
           VALUES (1, randomblob(16), 'me', '[]', 1);
         INSERT INTO history_endpoint
           (id, public_uuid, kind, name, rev)
           VALUES (1, randomblob(16), 'device_log', 'ipod', 1),
                  (2, randomblob(16), 'import', 'spotify', 1);
         INSERT INTO entity (id, kind, public_uuid, rev)
           VALUES (1, 'recording', randomblob(16), 1),
                  (2, 'track', randomblob(16), 1);
         INSERT INTO recording (id, public_uuid, rev) VALUES (1, randomblob(16), 1);
         INSERT INTO track (id, public_uuid, recording_id, rev)
           VALUES (2, randomblob(16), 1, 1);
         INSERT INTO device
           (id, public_uuid, kind, family, removable, name, setup, endpoint_id, format_json,
            id3v1, layout, music_root, when_full, on_connect, read_plays, scrobble_plays,
            log_clock, created_at_ms, rev)
           VALUES (1, randomblob(16), 'portable', 'rockbox', 1, 'ipod', 'new', 1, '{}',
                   0, 'by_album', 'Music', 'ask', 'nothing', 0, 0, 'utc', 100, 1);
         INSERT INTO device_epoch
           (id, device_id, number, root_uuid, started_at_ms, rev)
           VALUES (1, 1, 1, randomblob(16), 100, 1);
         INSERT INTO device_read
           (id, kind, endpoint_id, read_group_uuid, segment_ordinal, log_name, generation,
            file_hash, file_bytes, read_at_ms, host_server_id, rev)
           VALUES (1, 'device_log', 1, randomblob(16), 0, 'scrobble.log', 1, zeroblob(32), 10,
                   100, 1, 1);
         INSERT INTO device_object
           (id, device_id, epoch_id, track_id, source_item_id, source_revision_id,
            object_key, projection_key, size_bytes, sampled_hash, file_hash,
            written_at_ms, rev)
           VALUES (1, 1, 1, 2, 1, 1, 'a.flac', zeroblob(32), 100, zeroblob(32), zeroblob(32),
                   100, 1);",
    )
    .unwrap();
}

#[test]
fn device_log_object_source_item_triggers_hold() {
    let lib = library();
    seed_device_fixture(&lib);

    // device_log with device_object_id requires non-null matching source_item_id.
    assert!(
        lib.execute(
            "INSERT INTO history_observation
               (public_uuid, endpoint_id, external_key, kind, source_item_id, listener_id,
                captured_at_ms, received_at_ms, zone_basis, device_read_id, device_object_id,
                record_version, record, ingested_at_revision, rev)
             VALUES (randomblob(16), 1, X'01', 'device_log', NULL, 1, 100, 100, 'none', 1, 1, 1,
                     '{}', 1, 1)",
            [],
        )
        .is_err()
    );
    assert!(
        lib.execute(
            "INSERT INTO history_observation
               (public_uuid, endpoint_id, external_key, kind, source_item_id, listener_id,
                captured_at_ms, received_at_ms, zone_basis, device_read_id, device_object_id,
                record_version, record, ingested_at_revision, rev)
             VALUES (randomblob(16), 1, X'02', 'device_log', 2, 1, 100, 100, 'none', 1, 1, 1,
                     '{}', 1, 1)",
            [],
        )
        .is_err()
    );
    lib.execute(
        "INSERT INTO history_observation
           (public_uuid, endpoint_id, external_key, kind, source_item_id, listener_id,
            captured_at_ms, received_at_ms, zone_basis, device_read_id, device_object_id,
            record_version, record, ingested_at_revision, rev)
         VALUES (randomblob(16), 1, X'03', 'device_log', 1, 1, 100, 100, 'none', 1, 1, 1, '{}',
                 1, 1)",
        [],
    )
    .unwrap();
}

#[test]
fn device_endpoint_triggers_hold() {
    let lib = library();
    seed_device_fixture(&lib);

    lib.execute(
        "INSERT INTO history_observation
           (public_uuid, endpoint_id, external_key, kind, source_item_id, listener_id,
            captured_at_ms, received_at_ms, zone_basis, device_read_id, device_object_id,
            record_version, record, ingested_at_revision, rev)
         VALUES (randomblob(16), 1, X'03', 'device_log', 1, 1, 100, 100, 'none', 1, 1, 1, '{}',
                 1, 1)",
        [],
    )
    .unwrap();

    // A device endpoint kind cannot change or be replaced via DELETE+INSERT while a device uses it.
    assert!(
        lib.execute(
            "UPDATE history_endpoint SET kind = 'import' WHERE id = 1",
            []
        )
        .is_err()
    );
    assert!(
        lib.execute(
            "INSERT OR REPLACE INTO history_endpoint (id, public_uuid, kind, name, rev)
             VALUES (1, randomblob(16), 'service', 'scrobble', 2)",
            [],
        )
        .is_err()
    );

    // A device endpoint cannot be reassigned once an observation references its file.
    lib.execute(
        "INSERT INTO history_endpoint (id, public_uuid, kind, name, rev)
         VALUES (3, randomblob(16), 'device_log', 'ipod2', 1)",
        [],
    )
    .unwrap();
    let dev_err = lib
        .execute("UPDATE device SET endpoint_id = 3 WHERE id = 1", [])
        .unwrap_err()
        .to_string();
    assert!(
        dev_err.contains("endpoint cannot change"),
        "unexpected device endpoint error: {dev_err}"
    );
    let rep_dev_err = lib
        .execute(
            "INSERT OR REPLACE INTO device
               (id, public_uuid, kind, family, removable, name, setup, endpoint_id, format_json,
                id3v1, layout, music_root, when_full, on_connect, read_plays, scrobble_plays,
                log_clock, created_at_ms, rev)
             VALUES (1, randomblob(16), 'portable', 'rockbox', 1, 'ipod', 'new', 3, '{}',
                     0, 'by_album', 'Music', 'ask', 'nothing', 0, 0, 'utc', 100, 2)",
            [],
        )
        .unwrap_err()
        .to_string();
    assert!(
        rep_dev_err.contains("endpoint cannot change"),
        "unexpected device replace error: {rep_dev_err}"
    );
    // A device with only a device_counter_snapshot (no history_observation) is also locked.
    lib.execute_batch(
        "INSERT INTO history_endpoint (id, public_uuid, kind, name, rev)
           VALUES (4, randomblob(16), 'device_counter', 'zune4', 1);
         INSERT INTO device
           (id, public_uuid, kind, family, removable, name, setup, endpoint_id, format_json,
            id3v1, layout, music_root, when_full, on_connect, read_plays, scrobble_plays,
            log_clock, created_at_ms, rev)
           VALUES (2, randomblob(16), 'portable', 'zune', 1, 'zune2', 'new', 4, '{}',
                   0, 'by_album', 'Music', 'ask', 'nothing', 0, 0, NULL, 100, 1);
         INSERT INTO device_epoch
           (id, device_id, number, root_uuid, started_at_ms, rev)
           VALUES (2, 2, 1, randomblob(16), 100, 1);
         INSERT INTO device_object
           (id, device_id, epoch_id, track_id, source_item_id, source_revision_id,
            object_key, projection_key, size_bytes, sampled_hash, file_hash,
            written_at_ms, rev)
           VALUES (2, 2, 2, 2, 1, 1, 'b.flac', zeroblob(32), 100, zeroblob(32), zeroblob(32),
                   100, 1);
         INSERT INTO device_counter_snapshot
           (id, endpoint_id, read_id, device_object_id, object_key, kind, taken_at_ms,
            play_count, raw_device_rating, rev)
           VALUES (1, 4, NULL, 2, 'b.flac', 'written', 100, 0, 0, 1);
         INSERT INTO history_endpoint (id, public_uuid, kind, name, rev)
           VALUES (5, randomblob(16), 'device_counter', 'zune5', 1);",
    )
    .unwrap();
    let snap_err = lib
        .execute("UPDATE device SET endpoint_id = 5 WHERE id = 2", [])
        .unwrap_err()
        .to_string();
    assert!(
        snap_err.contains("endpoint cannot change"),
        "unexpected device snapshot error: {snap_err}"
    );
}

#[test]
fn device_log_clock_matches_its_endpoint_kind() {
    let lib = library();
    seed_device_fixture(&lib);
    lib.execute(
        "INSERT INTO history_endpoint (id, public_uuid, kind, name, rev)
         VALUES (3, randomblob(16), 'device_counter', 'zune', 1)",
        [],
    )
    .unwrap();
    let device = |id: i64, endpoint: i64, clock: Option<&str>| {
        lib.execute(
            "INSERT INTO device
               (id, public_uuid, kind, family, removable, name, setup, endpoint_id, format_json,
                id3v1, layout, music_root, when_full, on_connect, read_plays, scrobble_plays,
                log_clock, created_at_ms, rev)
             VALUES (?1, randomblob(16), 'portable', 'zune', 1, 'zune', 'new', ?2, '{}',
                     0, 'by_album', 'Music', 'ask', 'nothing', 0, 0, ?3, 100, 1)",
            rusqlite::params![id, endpoint, clock],
        )
    };
    let kind_err = |result: rusqlite::Result<usize>| {
        let err = result.unwrap_err().to_string();
        assert!(err.contains("a device with a log clock"), "{err}");
    };
    // A log clock goes with a device_log endpoint, and none with a counter one.
    kind_err(device(2, 3, Some("utc")));
    kind_err(device(2, 1, None));
    device(2, 3, None).unwrap();
    kind_err(lib.execute("UPDATE device SET log_clock = 'local' WHERE id = 2", []));
    kind_err(lib.execute("UPDATE device SET log_clock = NULL WHERE id = 1", []));

    // A read is of its endpoint's kind.
    let read = |id: i64, kind: &str, endpoint: i64| {
        let log = kind == "device_log";
        lib.execute(
            "INSERT INTO device_read
               (id, kind, endpoint_id, read_group_uuid, segment_ordinal, log_name, generation,
                file_hash, file_bytes, read_at_ms, host_server_id, rev)
             VALUES (?1, ?2, ?3, CASE WHEN ?4 THEN randomblob(16) END, CASE WHEN ?4 THEN 0 END,
                     CASE WHEN ?4 THEN 'l.log' END, CASE WHEN ?4 THEN 1 END,
                     CASE WHEN ?4 THEN zeroblob(32) END, CASE WHEN ?4 THEN 1 END, 100, 1, 1)",
            rusqlite::params![id, kind, endpoint, log],
        )
    };
    for (kind, endpoint) in [("device_log", 3), ("device_counter", 1)] {
        let err = read(2, kind, endpoint).unwrap_err().to_string();
        assert!(err.contains("a log read requires"), "{err}");
    }
    read(2, "device_counter", 3).unwrap();

    // A counter endpoint a device is read from stays one.
    for change in [
        "UPDATE history_endpoint SET kind = 'device_log' WHERE id = 3",
        "DELETE FROM history_endpoint WHERE id = 3",
    ] {
        let err = lib.execute(change, []).unwrap_err().to_string();
        assert!(err.contains("stays one"), "{change}: {err}");
    }
}

#[test]
fn import_run_triggers_hold() {
    let lib = library();
    seed_device_fixture(&lib);

    // import_run moves only one way: 'applied' -> 'undone', never back.
    lib.execute(
        "INSERT INTO import_run
           (id, public_uuid, endpoint_id, applied_by_server_id, reader, records_hash,
            streams, new_streams, state, applied_at_ms, created_at_ms, rev)
         VALUES (1, randomblob(16), 2, 1, 'ritornelctl', zeroblob(32), 1, 1, 'applied',
                 100, 100, 1)",
        [],
    )
    .unwrap();
    lib.execute(
        "UPDATE import_run SET state = 'undone', undone_at_ms = 200, rev = 2 WHERE id = 1",
        [],
    )
    .unwrap();
    assert!(
        lib.execute(
            "UPDATE import_run SET state = 'applied', rev = 3 WHERE id = 1",
            [],
        )
        .is_err()
    );
    let del_err = lib
        .execute("DELETE FROM import_run WHERE id = 1", [])
        .unwrap_err()
        .to_string();
    assert!(
        del_err.contains("immutable"),
        "unexpected delete error: {del_err}"
    );
    let rep_err = lib
        .execute(
            "INSERT OR REPLACE INTO import_run
               (id, public_uuid, endpoint_id, applied_by_server_id, reader, records_hash,
                streams, new_streams, state, applied_at_ms, created_at_ms, rev)
             VALUES (1, randomblob(16), 2, 1, 'ritornelctl', zeroblob(32), 1, 1, 'applied',
                     100, 100, 3)",
            [],
        )
        .unwrap_err()
        .to_string();
    assert!(
        rep_err.contains("immutable"),
        "unexpected replace error: {rep_err}"
    );
}

#[test]
fn placement_release_link_check_constraints_hold() {
    let lib = library();
    seed_device_fixture(&lib);
    lib.execute_batch(
        "INSERT INTO entity (id, kind, public_uuid, rev)
           VALUES (3, 'release_group', randomblob(16), 1),
                  (4, 'release', randomblob(16), 1);
         INSERT INTO source_item
           (id, public_uuid, source_id, item_kind, provider_key, first_seen_at_ms, rev)
           VALUES (3, randomblob(16), 1, 'file', 'c.flac', 100, 1);",
    )
    .unwrap();
    // Both NULL when track_id is NULL is valid; non-null release_id requires
    // release_group_id and track_id.
    lib.execute(
        "INSERT INTO placement
           (source_item_id, recording_id, track_id, release_id, release_group_id, method, rev)
         VALUES (1, 1, NULL, NULL, NULL, 'new', 1)",
        [],
    )
    .unwrap();
    assert!(
        lib.execute(
            "INSERT INTO placement
               (source_item_id, recording_id, track_id, release_id, release_group_id, method, rev)
             VALUES (2, 1, 2, 4, NULL, 'new', 1)",
            [],
        )
        .is_err()
    );
    assert!(
        lib.execute(
            "INSERT INTO placement
               (source_item_id, recording_id, track_id, release_id, release_group_id, method, rev)
             VALUES (2, 1, 2, NULL, 3, 'new', 1)",
            [],
        )
        .is_err()
    );
    assert!(
        lib.execute(
            "INSERT INTO placement
               (source_item_id, recording_id, track_id, release_id, release_group_id, method, rev)
             VALUES (2, 1, NULL, 4, 3, 'new', 1)",
            [],
        )
        .is_err()
    );
    lib.execute(
        "INSERT INTO placement
           (source_item_id, recording_id, track_id, release_id, release_group_id, method, rev)
         VALUES (3, 1, 2, 4, 3, 'new', 1)",
        [],
    )
    .unwrap();
}
