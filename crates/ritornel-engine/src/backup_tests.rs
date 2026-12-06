use std::sync::Arc;

use super::*;
use crate::testing::FixedClock;
use crate::{OsEntropy, ServerStore};

struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let path = tempfile::Builder::new()
            .prefix(&format!("ritornel-engine-backup-{name}-"))
            .tempdir()
            .unwrap()
            .keep();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const NOW_MS: i64 = 1_763_000_000_000;

fn open(path: &Path) -> ServerStore {
    ServerStore::open(path, Arc::new(FixedClock::at(NOW_MS)), Arc::new(OsEntropy)).unwrap()
}

#[test]
fn migration_state_tracks_commits_in_the_wal_and_ignores_rolled_back_updates() {
    let scratch = Scratch::new("migration-state");
    let path = scratch.0.join("server.db");
    drop(open(&path));
    let writer = rusqlite::Connection::open(&path).unwrap();
    writer
        .execute_batch(
            "PRAGMA journal_mode=DELETE;
             INSERT INTO observation_outbox (
               listen_uuid, listener_uuid, played_on_server_uuid, player_uuid,
               appearance_uuid, asset_uuid, copy_kind, source_item_uuid,
               source_revision_no, started_at_ms, started_mono_ms, boot_uuid,
               start_reason, start_position_ms, track_duration_ms, context_kind,
               shuffle, checkpoint_position_ms, checkpoint_at_ms,
               end_position_ms, end_reason, ended_at_ms,
               next_attempt_at_ms, queued_at_ms)
             VALUES
               (x'01010101010101010101010101010101', zeroblob(16), zeroblob(16), zeroblob(16),
                zeroblob(16), zeroblob(16), 'master', zeroblob(16), 1, 0, 0, zeroblob(16),
                'user_pick', 0, 1, 'manual', 0, 0, 0, 0, 'finished', 0, 0, 0),
               (x'02020202020202020202020202020202', zeroblob(16), zeroblob(16), zeroblob(16),
                zeroblob(16), zeroblob(16), 'master', zeroblob(16), 1, 0, 0, zeroblob(16),
                'user_pick', 0, 1, 'manual', 0, 0, 0, 0, 'finished', 0, 0, 0)",
        )
        .unwrap();
    let state = || MigrationState::read(&path, &scratch.0.join("library.db")).unwrap();
    let before = state();
    writer.execute_batch("PRAGMA journal_mode=WAL").unwrap();
    assert_eq!(state(), before);
    writer
        .execute_batch("BEGIN; UPDATE observation_outbox SET attempts = attempts + 1 WHERE id = 1")
        .unwrap();
    assert_eq!(state(), before);
    writer.execute_batch("ROLLBACK").unwrap();
    assert_eq!(state(), before);
    writer
        .execute(
            "UPDATE observation_outbox SET attempts = attempts + 1 WHERE id = 1",
            [],
        )
        .unwrap();
    assert_ne!(state(), before);
    writer
        .execute_batch(
            r#"INSERT INTO command_receipt
        (command_uuid, request_fingerprint, method, result_json, created_at_ms)
        VALUES (zeroblob(16), zeroblob(32), 'playback.move', '{"status":"accepted"}', 0)"#,
        )
        .unwrap();
    let accepted = state();
    writer
        .execute(
            r#"UPDATE command_receipt SET result_json = '{"status":"done"}'"#,
            [],
        )
        .unwrap();
    assert!(
        !accepted
            .unchanged(&path, &scratch.0.join("library.db"))
            .unwrap()
    );
}

/// A queue's entries are not hashed one by one: the revision of the
/// player's session stands for them, whichever player's they are.
#[test]
fn migration_state_tracks_every_players_queue_and_open_listen() {
    let scratch = Scratch::new("migration-state-players");
    let server = scratch.0.join("server.db");
    let library = scratch.0.join("library.db");
    drop(open(&server));
    let db = rusqlite::Connection::open(&server).unwrap();
    for player in [1_u8, 2] {
        db.execute(
            "INSERT INTO playback_session (player_uuid, updated_at_ms) VALUES (?1, 0)",
            [[player; 16]],
        )
        .unwrap();
        db.execute(
            "INSERT INTO queue_entry
               (player_uuid, public_uuid, appearance_uuid, position, context_kind, added_at_ms)
             VALUES (?1, zeroblob(16), zeroblob(16), 1, 'manual', 0)",
            [[player; 16]],
        )
        .unwrap();
        db.execute(
            "INSERT INTO observation_outbox
               (listen_uuid, listener_uuid, played_on_server_uuid, player_uuid, appearance_uuid,
                asset_uuid, copy_kind, source_item_uuid, source_revision_no, started_at_ms,
                started_mono_ms, boot_uuid, start_reason, start_position_ms, track_duration_ms,
                context_kind, shuffle, checkpoint_position_ms, checkpoint_at_ms)
             VALUES (?1, zeroblob(16), zeroblob(16), ?1, zeroblob(16), zeroblob(16), 'master',
                     zeroblob(16), 1, 0, 0, zeroblob(16), 'user_pick', 0, 1, 'manual', 0, 0, 0)",
            [[player; 16]],
        )
        .unwrap();
    }
    for player in [1_u8, 2] {
        for (table, change) in [
            ("playback_session", "queue_revision = queue_revision + 1"),
            ("queue_entry", "failed_reason = 'missing'"),
            ("observation_outbox", "ms_played = ms_played + 5000"),
            (
                "observation_outbox",
                "end_position_ms = 0, end_reason = 'crash', ended_at_ms = 0, \
                 next_attempt_at_ms = 0, queued_at_ms = 0",
            ),
        ] {
            let before = MigrationState::read(&server, &library).unwrap();
            db.execute(
                &format!("UPDATE {table} SET {change} WHERE player_uuid = ?1"),
                [[player; 16]],
            )
            .unwrap();
            assert!(
                !before.unchanged(&server, &library).unwrap(),
                "{table} of player {player}"
            );
        }
    }
}

#[test]
fn the_receipt_fingerprint_tracks_new_commands_as_older_receipts_expire() {
    let scratch = Scratch::new("receipt-state");
    let server = scratch.0.join("server.db");
    let library = scratch.0.join("library.db");
    let store = open(&server);
    let db = rusqlite::Connection::open(&server).unwrap();
    let record = |key: u8, at_ms: i64| {
        db.execute(
            "INSERT INTO command_receipt
             (command_uuid, request_fingerprint, method, result_json, created_at_ms)
             VALUES (?1, zeroblob(32), 'queue.clear', 'null', ?2)",
            ([key; 16], at_ms),
        )
        .unwrap();
    };
    record(1, 0);
    record(2, NOW_MS);
    let snapshot = MigrationState::read(&server, &library).unwrap();
    store.prune_receipts().unwrap();
    let remaining: i64 = db
        .query_row("SELECT count(*) FROM command_receipt", [], |r| r.get(0))
        .unwrap();
    assert_eq!(remaining, 1);
    assert!(snapshot.unchanged(&server, &library).unwrap());
    record(3, NOW_MS);
    assert!(!snapshot.unchanged(&server, &library).unwrap());
}

#[test]
fn a_live_database_is_copied_whole_while_it_is_written() {
    let scratch = Scratch::new("live");
    let path = scratch.0.join("server.db");
    let store = open(&path);
    store.ensure_identity("desk").unwrap();
    store.set_watching(false).unwrap();

    // The store is open, its writer holds the file and its log, and
    // what was committed is in the log rather than the file.
    let copy = scratch.0.join("copy.db");
    copy_database(&path, &copy).unwrap();
    // One file, with nothing of a log beside it.
    assert!(!scratch.0.join("copy.db-wal").exists());
    let reopened = open(&copy);
    assert!(!reopened.watching().unwrap());
    assert_eq!(
        reopened.ensure_identity("other").unwrap().0,
        store.ensure_identity("desk").unwrap().0
    );

    // A copy is never written over anything.
    assert!(matches!(
        copy_database(&path, &copy),
        Err(Error::Invalid(_))
    ));
}

// A link to itself is a file whose details cannot be read, as one on a
// failing disk or in a folder closed to the server is; the link is
// made differently on each system, and on Windows only with a
// privilege a test does not have.
#[cfg(unix)]
#[test]
fn a_database_whose_details_cannot_be_read_is_an_error_and_not_nothing_to_migrate() {
    let scratch = Scratch::new("unreadable");
    let path = scratch.0.join("library.db");
    std::os::unix::fs::symlink(&path, &path).unwrap();
    assert!(pending_migrations(&path, Database::Library).is_err());
}

#[test]
fn a_server_put_back_from_a_backup_scrobbles_nothing_until_it_is_turned_on_again() {
    use crate::{PlaceCheck, ScrobblingPlace, ServiceKey};
    let scratch = Scratch::new("unbound");
    let place = ScrobblingPlace::new("this machine", "/invented/data".to_owned());
    let path = scratch.0.join("server.db");
    let server = open(&path);
    let account = Id::from_bytes([7; 16]);
    // With no session that scrobbles, a copy is not changed.
    let idle = scratch.0.join("idle.db");
    copy_database(&path, &idle).unwrap();
    assert!(!unbind_scrobbling(&idle).unwrap());

    server
        .save_service_session("lastfm", account, "someone", &ServiceKey::new("KEY"), false)
        .unwrap();
    server.set_scrobbling("lastfm", Some(&place)).unwrap();
    let copy = scratch.0.join("copy.db");
    copy_database(&path, &copy).unwrap();
    assert!(unbind_scrobbling(&copy).unwrap());
    // The server copied still scrobbles where it was turned on.
    let check = |store: &ServerStore| {
        store
            .check_scrobbling_place("lastfm", Some(&place))
            .unwrap()
    };
    assert_eq!(check(&server), PlaceCheck::Same);
    drop(server);

    // Put back, even where it was taken, it scrobbles nothing, as an
    // older build that knows no place finds it too; this one says so
    // once. Turned on again, it scrobbles there.
    let restored = open(&copy);
    let session = restored.service_session("lastfm").unwrap().unwrap();
    assert_eq!(session.scrobble_from_ms, None);
    assert_eq!(session.key.expose(), "KEY", "the session itself is kept");
    assert_eq!(check(&restored), PlaceCheck::Restored);
    assert_eq!(check(&restored), PlaceCheck::Same);
    restored.set_scrobbling("lastfm", Some(&place)).unwrap();
    assert_eq!(check(&restored), PlaceCheck::Same);
}

#[test]
fn a_library_put_back_from_a_backup_scrobbles_nothing_until_an_import_has_run() {
    use crate::{Held, LibraryStore, WriteRequest};
    let scratch = Scratch::new("held");
    let clock = Arc::new(FixedClock::at(1_763_000_000_000));
    let server = open(&scratch.0.join("server.db"));
    let (identity, _) = server.ensure_identity("desk").unwrap();
    let path = scratch.0.join("library.db");
    let (library, _) = LibraryStore::create(
        &path,
        &identity,
        WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        },
        |_| String::new(),
        clock.clone(),
        Arc::new(OsEntropy),
    )
    .unwrap();
    // With no service accounts, a copy is not held.
    let idle = scratch.0.join("idle.db");
    copy_database(&path, &idle).unwrap();
    assert!(!hold_sending(&idle, 1_762_000_000_000).unwrap());

    // With two service accounts and zero pending deliveries (e.g. only
    // unplanned, staged, or satellite outbox plays may exist), the copy
    // holds each account independently.
    let first = library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let second = library
        .history()
        .ensure_service_account("lastfm", "another", None)
        .unwrap();
    let copy = scratch.0.join("copy.db");
    copy_database(&path, &copy).unwrap();
    assert!(hold_sending(&copy, 1_762_000_000_000).unwrap());
    // The library copied is not held.
    assert_eq!(library.history().held_for_import(first).unwrap(), None);
    assert_eq!(library.history().held_for_import(second).unwrap(), None);
    assert_eq!(library.history().any_held_for_import().unwrap(), None);
    drop(library);

    // Put back and opened, each account is held from then on, and opened
    // again it keeps that time.
    let restored = LibraryStore::open(
        &copy,
        identity.server_id,
        clock.clone(),
        Arc::new(OsEntropy),
    )
    .unwrap();
    // The backup copy also keeps the legacy global key for downgrade/revert
    // safety; opening on this binary expands and removes the global key.
    let has_legacy = || {
        restored
            .read(|connection| {
                Ok(connection.query_row(
                    "SELECT EXISTS (SELECT 1 FROM library_setting WHERE key = ?1)",
                    [ritornel_history::test_helpers::HELD_SETTING],
                    |row| row.get::<_, bool>(0),
                )?)
            })
            .unwrap()
    };
    assert!(has_legacy());
    let held = Some(Held {
        taken_at_ms: 1_762_000_000_000,
        since_ms: Some(1_763_000_000_000),
    });
    assert_eq!(
        restored.history().opened_restored(Some(first)).unwrap(),
        held
    );
    assert!(!has_legacy());
    clock.set(1_763_000_500_000);
    assert_eq!(
        restored.history().opened_restored(Some(first)).unwrap(),
        held
    );
    assert_eq!(restored.history().held_for_import(first).unwrap(), held);
    assert_eq!(restored.history().held_for_import(second).unwrap(), held);
    // An import for the first account lifts only its hold, leaving the
    // second account held until it syncs too. Once the active account is
    // released (or when signed out after first open), a dormant orphan
    // hold stays persisted without re-reporting a restore on later starts.
    assert!(restored.history().release_hold(first).unwrap());
    assert!(!restored.history().release_hold(first).unwrap());
    assert_eq!(restored.history().held_for_import(first).unwrap(), None);
    assert_eq!(restored.history().held_for_import(second).unwrap(), held);
    assert_eq!(
        restored.history().opened_restored(Some(first)).unwrap(),
        None
    );
    assert_eq!(restored.history().opened_restored(None).unwrap(), None);
    assert_eq!(
        restored.history().opened_restored(Some(second)).unwrap(),
        held
    );
    assert!(restored.history().release_hold(second).unwrap());
    assert!(!restored.history().release_hold(second).unwrap());
    assert_eq!(restored.history().held_for_import(second).unwrap(), None);
    assert_eq!(
        restored.history().opened_restored(Some(second)).unwrap(),
        None
    );
}

#[test]
fn the_ids_a_database_records_are_read_without_changing_it() {
    let scratch = Scratch::new("recorded");
    let server = scratch.0.join("server.db");
    let library = scratch.0.join("library.db");
    // Missing, then empty: none.
    assert_eq!(recorded_id(&server, Database::Server).unwrap(), None);
    std::fs::write(&server, b"").unwrap();
    assert_eq!(recorded_id(&server, Database::Server).unwrap(), None);
    std::fs::remove_file(&server).unwrap();

    // A database with none of the table: none.
    rusqlite::Connection::open(&library)
        .unwrap()
        .execute_batch("CREATE TABLE other (id INTEGER)")
        .unwrap();
    assert_eq!(recorded_id(&library, Database::Library).unwrap(), None);
    std::fs::remove_file(&library).unwrap();

    // The table, but no row yet: none.
    let mut db = rusqlite::Connection::open(&server).unwrap();
    migrate::run(
        &mut db,
        &migrate::SERVER[..1],
        &FixedClock::at(1_763_000_000_000),
    )
    .unwrap();
    drop(db);
    assert_eq!(recorded_id(&server, Database::Server).unwrap(), None);
    std::fs::remove_file(&server).unwrap();

    // A server that knows itself.
    let store = open(&server);
    let (identity, _) = store.ensure_identity("desk").unwrap();
    drop(store);
    assert_eq!(
        recorded_id(&server, Database::Server).unwrap(),
        Some(identity.server_id)
    );

    // A v0.1 library, which this program imports rather than migrates,
    // and which reading leaves as it was.
    let mut db = rusqlite::Connection::open(&library).unwrap();
    crate::testing::in_place(&mut db, 2);
    db.execute_batch(include_str!(
        "../../ritornel-migrate/tests/fixtures/library/0002.sql"
    ))
    .unwrap();
    drop(db);
    let before = std::fs::read(&library).unwrap();
    assert_eq!(
        recorded_id(&library, Database::Library).unwrap(),
        Some(Id::from_bytes([0x02; 16]))
    );
    assert!(
        pending_migrations(&library, Database::Library)
            .unwrap()
            .is_none()
    );
    assert_eq!(std::fs::read(&library).unwrap(), before);
}

#[test]
fn the_id_of_a_database_in_use_is_its_last_commit_and_reading_it_changes_nothing() {
    let scratch = Scratch::new("recorded-wal");
    let path = scratch.0.join("server.db");
    let mut writer = rusqlite::Connection::open(&path).unwrap();
    writer.pragma_update(None, "journal_mode", "WAL").unwrap();
    // What is committed stays in the log, not the file.
    writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    migrate::run(
        &mut writer,
        &migrate::SERVER[..1],
        &FixedClock::at(1_763_000_000_000),
    )
    .unwrap();
    writer
        .execute(
            "INSERT INTO server_identity
               (id, server_uuid, secret_signing_key, public_key, name, created_at_ms)
             VALUES (1, ?1, zeroblob(32), zeroblob(32), 'desk', 0)",
            [vec![0x0a_u8; 16]],
        )
        .unwrap();
    let log = scratch.0.join("server.db-wal");
    assert!(std::fs::metadata(&log).unwrap().len() > 0);
    // And a change not yet committed.
    writer
        .execute_batch("BEGIN; UPDATE server_identity SET server_uuid = zeroblob(16) WHERE id = 1")
        .unwrap();
    let before = (std::fs::read(&path).unwrap(), std::fs::read(&log).unwrap());

    assert_eq!(
        recorded_id(&path, Database::Server).unwrap(),
        Some(Id::from_bytes([0x0a; 16]))
    );
    assert_eq!(
        (std::fs::read(&path).unwrap(), std::fs::read(&log).unwrap()),
        before
    );
    writer.execute_batch("ROLLBACK").unwrap();
}

#[test]
fn a_file_that_is_not_a_database_has_no_id_to_read() {
    let scratch = Scratch::new("recorded-corrupt");
    let path = scratch.0.join("library.db");
    std::fs::write(&path, b"not a database at all ".repeat(200)).unwrap();
    assert!(recorded_id(&path, Database::Library).is_err());
}

#[test]
fn only_a_database_with_data_and_an_older_schema_is_pending() {
    let scratch = Scratch::new("pending");
    let path = scratch.0.join("server.db");
    // Missing, then empty: nothing to lose.
    assert_eq!(pending_migrations(&path, Database::Server).unwrap(), None);
    std::fs::write(&path, b"").unwrap();
    assert_eq!(pending_migrations(&path, Database::Server).unwrap(), None);

    // Up to date.
    drop(open(&path));
    assert_eq!(pending_migrations(&path, Database::Server).unwrap(), None);

    // A program that knows one migration more would take it forward.
    let connection = Location::File(path.clone())
        .open(OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap();
    let mut newer = migrate::SERVER.to_vec();
    let current = crate::SERVER_SCHEMA_VERSION;
    newer.push(Migration {
        version: current + 1,
        name: "next",
        sql: "",
    });
    assert_eq!(
        pending_in(&connection, &newer).unwrap(),
        Some(Pending {
            from: current,
            to: current + 1
        })
    );
    // And one that knows fewer would refuse to open it, so there is
    // nothing to copy for.
    assert_eq!(pending_in(&connection, &[]).unwrap(), None);
}

#[cfg(feature = "portable-sync")]
mod migration_state {
    use super::*;

    #[test]
    fn eject_receipt_transition_invalidates_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        let server_path = dir.path().join("server.db");
        let library_path = dir.path().join("library.db");
        let server = open(&server_path);
        let (identity, _) = server.ensure_identity("desk").unwrap();
        let (library, _) = crate::LibraryStore::create_in_memory(
            &identity,
            crate::WriteRequest {
                method: "test.init",
                command: None,
                client: None,
            },
            |_| String::new(),
            Arc::new(FixedClock::at(1_760_000_000_000)),
            Arc::new(crate::testing::CountingEntropy::default()),
        )
        .unwrap();
        let command = crate::Command {
            id: Id::from_bytes([0x55; 16]),
            fingerprint: crate::Fingerprint::of("devices.eject", b"target"),
        };
        let boot = Id::from_bytes([0x66; 16]);
        let target = Id::from_bytes([0x77; 16]);
        server
            .begin_eject(command, "devices.eject", boot, 1, vec![target])
            .unwrap();
        let before = MigrationState::read(&server_path, &library_path).unwrap();
        assert!(before.unchanged(&server_path, &library_path).unwrap());

        // Only the in-place `Begun -> Refused` UPDATE runs after `before`
        // is captured, proving the fingerprint covers eject receipt state.
        server
            .end_eject(&library, command, Some(crate::sync::Eject::Refused), None)
            .unwrap();
        assert!(!before.unchanged(&server_path, &library_path).unwrap());
    }
}

#[test]
fn copy_durable_library_refuses_unsettled_catalog_revision() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("library.db");
    let dst = dir.path().join("copy.db");
    let server = open(&dir.path().join("server.db"));
    let (identity, _) = server.ensure_identity("desk").unwrap();
    let (library, _) = crate::LibraryStore::create(
        &src,
        &identity,
        crate::WriteRequest {
            method: "test.init",
            command: None,
            client: None,
        },
        |_| String::new(),
        Arc::new(FixedClock::at(1_760_000_000_000)),
        Arc::new(crate::testing::CountingEntropy::default()),
    )
    .unwrap();
    library.close().unwrap();

    let conn = Connection::open(&src).unwrap();
    conn.execute(
        "UPDATE library_meta SET catalog_revision = catalog_revision + 1 WHERE id = 1",
        [],
    )
    .unwrap();
    drop(conn);

    let err = copy_durable_library(&src, &dst, 1_760_000_000_000).unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "{err:?}");
    assert!(!dst.exists());

    let conn = Connection::open(&src).unwrap();
    conn.execute(
        "UPDATE library_meta
         SET catalog_revision = projected_catalog_revision, history_rebuild_pending = 1
         WHERE id = 1",
        [],
    )
    .unwrap();
    drop(conn);

    let err = copy_durable_library(&src, &dst, 1_760_000_000_000).unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "{err:?}");
    assert!(!dst.exists());
}
