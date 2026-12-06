use serde_json::{Value, json};
use std::sync::Arc;

use ritornel_engine::{LibraryStore, OsEntropy, ServerStore, SystemClock, WriteRequest};

use super::*;
use crate::testing::Scratch;
use ritornel_contract::Id;

const AT: i64 = 1_763_744_462_123;

fn data(scratch: &Scratch) -> DataDir {
    let dir = DataDir::prepare(scratch.path().join("data")).unwrap();
    let store =
        ServerStore::open(&dir.server_db(), Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap();
    store.ensure_identity("desk").unwrap();
    dir
}

#[test]
fn retries_replace_missing_or_incomplete_snapshots_and_back_up_a_replaced_database() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let place = elsewhere(&scratch);
    let take = |at_ms| {
        before_migrations(&dir, Some(&place), at_ms, server_pending(), &|_| {})
            .unwrap()
            .taken
            .unwrap()
    };

    let first = take(AT);
    let steps = std::cell::RefCell::new(Vec::new());
    let again = before_migrations(&dir, Some(&place), AT + 1, server_pending(), &|step| {
        steps.borrow_mut().push(step)
    })
    .unwrap();
    assert_eq!(again.taken.as_ref(), Some(&first));
    assert_eq!(steps.into_inner(), [Preparing::Migration]);
    assert_eq!(finished(&place).len(), 1);

    std::fs::remove_dir_all(&first.path).unwrap();
    let replacement = take(AT + 1_000);
    assert_ne!(replacement.path, first.path);
    std::fs::remove_file(replacement.path.join("server.db")).unwrap();
    let complete = take(AT + 2_000);
    assert_ne!(complete.path, replacement.path);

    let other = Scratch::new();
    let other_dir = data(&other);
    std::fs::copy(other_dir.server_db(), dir.server_db()).unwrap();
    let restored = take(AT + 3_000);
    assert_ne!(restored.path, complete.path);
    assert_ne!(
        manifest_of(&complete.path)["serverId"],
        manifest_of(&restored.path)["serverId"]
    );
    assert_eq!(take(AT + 4_000), restored);
}

#[test]
fn a_partial_migration_takes_one_snapshot_of_the_new_starting_schemas() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    with_library(&dir);
    let both: &IsPending = &|_, _| Ok(Some(Pending { from: 1, to: 2 }));
    let library_only: &IsPending =
        &|_, db| Ok((db == Database::Library).then_some(Pending { from: 1, to: 2 }));
    let unplugged = scratch.path().join("unplugged");
    let run = |pending| before_migrations(&dir, Some(&unplugged), AT, pending, &|_| {}).unwrap();
    let first = run(both);
    assert!(first.failed.is_some());
    let partial = run(library_only);
    assert_eq!(finished(&dir.backups()).len(), 2);
    let again = run(library_only);
    assert!(again.taken.is_none());
    assert_eq!(again.failed, partial.failed);
    assert_eq!(finished(&dir.backups()).len(), 2);

    std::fs::write(dir.root().join(MIGRATION_BACKUP), b"{").unwrap();
    run(library_only);
    run(library_only);
    assert_eq!(finished(&dir.backups()).len(), 3);
}

#[test]
fn migration_reuse_expires_and_a_library_write_requires_a_new_copy() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    with_library(&dir);
    let place = elsewhere(&scratch);
    let take = |at| {
        before_migrations(&dir, Some(&place), at, server_pending(), &|_| {})
            .unwrap()
            .taken
            .unwrap()
    };
    let first = take(AT);
    assert_eq!(take(AT + REUSE_MS), first);
    let expired = take(AT + REUSE_MS + 1);
    assert_ne!(expired, first);
    let earlier = take(AT);
    assert_ne!(earlier, expired);
    rusqlite::Connection::open(dir.library_db())
        .unwrap()
        .execute("UPDATE library_meta SET rev = rev + 1", [])
        .unwrap();
    assert_ne!(take(AT), earlier);
}

/// A setting changed in place keeps the row count, row IDs and schema,
/// and still needs a new copy.
#[test]
fn a_setting_changed_in_place_requires_a_new_copy() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let server = rusqlite::Connection::open(dir.server_db()).unwrap();
    server
        .execute(
            "INSERT INTO server_setting (key, value_json) VALUES ('test.setting', '1')",
            [],
        )
        .unwrap();
    let place = elsewhere(&scratch);
    let take = |at| {
        before_migrations(&dir, Some(&place), at, server_pending(), &|_| {})
            .unwrap()
            .taken
            .unwrap()
    };
    let first = take(AT);
    assert_eq!(take(AT + 1), first);
    let changed = server
        .execute(
            "UPDATE server_setting SET value_json = '2' WHERE key = 'test.setting'",
            [],
        )
        .unwrap();
    assert_eq!(changed, 1);
    let updated = take(AT + 2);
    assert_ne!(updated, first);
    let value: String = rusqlite::Connection::open(updated.path.join("server.db"))
        .unwrap()
        .query_row(
            "SELECT value_json FROM server_setting WHERE key = 'test.setting'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(value, "2");
}

/// A library that does not open stops the start before old receipts
/// are swept or the marker of a migration's copy is cleared; one that
/// opens does both.
#[tokio::test]
async fn a_library_that_does_not_open_keeps_receipts_and_marker() {
    const THIRTY_DAYS_MS: i64 = 30 * 24 * 60 * 60 * 1_000;
    let scratch = Scratch::new();
    let dir = data(&scratch);
    with_library(&dir);
    let clock = Arc::new(crate::testing::SetClock::at(AT));
    let start = || async {
        crate::Server::start(
            crate::HeldDir::take(dir.root().to_owned())?,
            crate::Listen::on_port(0),
            clock.clone(),
            Arc::new(OsEntropy),
        )
        .await
    };
    start().await.unwrap().stop().await.unwrap();
    let library = rusqlite::Connection::open(dir.library_db()).unwrap();
    let (trigger, checksum): (String, Vec<u8>) = library
        .query_row(
            "SELECT (SELECT sql FROM sqlite_schema WHERE name = 'schema_migration_no_update'),
                    checksum
             FROM schema_migration WHERE version = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    library
        .execute_batch(
            "DROP TRIGGER schema_migration_no_update;
             UPDATE schema_migration SET checksum = zeroblob(32)",
        )
        .unwrap();
    let server = rusqlite::Connection::open(dir.server_db()).unwrap();
    server
        .execute(
            "INSERT INTO command_receipt
             (command_uuid, request_fingerprint, method, result_json, created_at_ms)
             VALUES (?1, zeroblob(32), 'queue.clear', 'null', ?2)",
            ([1u8; 16], AT - THIRTY_DAYS_MS - 1),
        )
        .unwrap();
    let receipts = || -> i64 {
        server
            .query_row("SELECT count(*) FROM command_receipt", [], |row| row.get(0))
            .unwrap()
    };
    let marker = dir.root().join(MIGRATION_BACKUP);
    std::fs::write(&marker, b"{}").unwrap();
    let started = start().await;
    assert!(
        matches!(
            started,
            Err(crate::Error::Library(
                ritornel_engine::Error::ChangedMigration { version: 1 }
            ))
        ),
        "{:?}",
        started.err()
    );
    assert_eq!(receipts(), 1);
    assert!(marker.exists());

    library
        .execute("UPDATE schema_migration SET checksum = ?1", [checksum])
        .unwrap();
    library.execute_batch(&trigger).unwrap();
    drop(library);
    start().await.unwrap().stop().await.unwrap();
    assert_eq!(receipts(), 0);
    assert!(!marker.exists());
}

#[test]
fn a_retry_promotes_a_local_snapshot_when_the_backup_disk_returns() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let place = scratch.path().join("backup-disk");
    let take = |at| before_migrations(&dir, Some(&place), at, server_pending(), &|_| {}).unwrap();
    assert!(take(AT).failed.is_some());
    assert!(take(AT + 1).failed.is_some());
    let local = finished(&dir.backups());
    assert_eq!(local.len(), 1);
    std::fs::create_dir(&place).unwrap();
    let promoted = take(AT + 2).taken.unwrap();
    assert_eq!(take(AT + 3).taken, Some(promoted.clone()));
    assert_eq!(finished(&place), [promoted.path]);
    assert_eq!(finished(&dir.backups()), local);
}

#[test]
fn a_marker_that_cannot_be_replaced_does_not_block_migration_after_the_copy() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    std::fs::create_dir(dir.root().join(MIGRATION_BACKUP)).unwrap();
    let steps = std::cell::RefCell::new(Vec::new());
    before_migrations(&dir, None, AT, server_pending(), &|step| {
        steps.borrow_mut().push(step)
    })
    .unwrap();
    assert_eq!(
        steps.into_inner(),
        [Preparing::Backup, Preparing::Migration]
    );
    assert_eq!(finished(&dir.backups()).len(), 1);
}

#[test]
fn with_no_place_named_nothing_is_written_anywhere() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let backups = Backups::new(None);
    assert!(matches!(
        backups.take(&dir, AT, BackupReason::OnDemand, About::default()),
        Err(BackupError::NoPlace)
    ));
    assert!(!dir.backups().exists());
}

#[test]
fn a_backup_is_a_whole_folder_of_its_own_in_the_place_named() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let place = scratch.path().join("elsewhere");
    std::fs::create_dir(&place).unwrap();
    std::fs::write(dir.config_toml(), "log_level = \"warn\"\n").unwrap();
    let backups = Backups::new(Some(place.clone()));

    let first = backups
        .take(&dir, AT, BackupReason::OnDemand, About::default())
        .unwrap();
    assert_eq!(first.path, place.join("ritornel-backup-2025-11-21-170102"));
    let mut names: Vec<_> = std::fs::read_dir(&first.path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    // No library was made, so there is none to copy.
    assert_eq!(
        names,
        ["README.txt", "backup.json", "config.toml", "server.db"]
    );
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(first.path.join("backup.json")).unwrap()).unwrap();
    assert_eq!(manifest["serverVersion"], env!("RITORNEL_VERSION_DISPLAY"));
    assert_eq!(manifest["reason"], "on_demand");
    // The two databases are copied one after the other, and the README
    // says what that means for a listen heard meanwhile.
    let readme = std::fs::read_to_string(first.path.join("README.txt")).unwrap();
    assert!(readme.contains("server.db first, then"), "{readme}");
    // It names the data directory it was taken from, whatever the
    // system.
    assert!(
        readme.contains(&format!("\n  {}\n", dir.root().display())),
        "{readme}"
    );
    assert!(!readme.contains("Application Support"), "{readme}");
    assert_eq!(manifest["takenAt"], "2025-11-21T17:01:02.123Z");

    // A second in the same second is told apart, and nothing is left
    // half written.
    let second = backups
        .take(&dir, AT, BackupReason::OnDemand, About::default())
        .unwrap();
    assert_eq!(
        second.path,
        place.join("ritornel-backup-2025-11-21-170102-2")
    );
    assert!(std::fs::read_dir(&place).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with('.')
    }));
    // And nothing was written in the data directory.
    assert!(!dir.backups().exists());
}

#[test]
fn a_backup_of_a_library_with_nothing_waiting_to_be_sent_holds_nothing_back() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let store =
        ServerStore::open(&dir.server_db(), Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap();
    let (identity, _) = store.ensure_identity("desk").unwrap();
    let open = |path: &Path| {
        LibraryStore::open(
            path,
            identity.server_id,
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .unwrap()
    };
    drop(
        LibraryStore::create(
            &dir.library_db(),
            &identity,
            WriteRequest {
                method: "library.create",
                command: None,
                client: None,
            },
            |_| String::new(),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .unwrap(),
    );
    let place = elsewhere(&scratch);
    let taken = backup(&dir, &place, About::default()).unwrap();
    // With no service accounts there is nothing to hold back.
    assert_eq!(
        open(&dir.library_db())
            .history()
            .any_held_for_import()
            .unwrap(),
        None
    );
    assert_eq!(
        open(&taken.path.join("library.db"))
            .history()
            .any_held_for_import()
            .unwrap(),
        None
    );
    let readme = std::fs::read_to_string(taken.path.join("README.txt")).unwrap();
    // Nor does its README say scrobbling waits.
    assert!(!readme.contains("scrobbles nothing"), "{readme}");
}

#[test]
fn a_backup_of_a_library_with_accounts_holds_each_even_without_pending_deliveries() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let store =
        ServerStore::open(&dir.server_db(), Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap();
    let (identity, _) = store.ensure_identity("desk").unwrap();
    let open = |path: &Path| {
        LibraryStore::open(
            path,
            identity.server_id,
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .unwrap()
    };
    let (library, _) = ritornel_engine::LibraryStore::create(
        &dir.library_db(),
        &identity,
        ritornel_engine::WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        },
        |_| String::new(),
        Arc::new(SystemClock),
        Arc::new(OsEntropy),
    )
    .unwrap();
    let first = library
        .history()
        .ensure_service_account("lastfm", "first", None)
        .unwrap();
    let second = library
        .history()
        .ensure_service_account("lastfm", "second", None)
        .unwrap();
    drop(library);
    let place = elsewhere(&scratch);
    let taken = backup(&dir, &place, About::default()).unwrap();
    // The live library is untouched; the backup holds every account.
    assert_eq!(
        open(&dir.library_db())
            .history()
            .any_held_for_import()
            .unwrap(),
        None
    );
    let copy = open(&taken.path.join("library.db"));
    assert!(copy.history().held_for_import(first).unwrap().is_some());
    assert!(copy.history().held_for_import(second).unwrap().is_some());
    let readme = std::fs::read_to_string(taken.path.join("README.txt")).unwrap();
    assert!(readme.contains("scrobbles nothing"), "{readme}");
}

#[test]
fn two_writers_backing_up_to_one_place_in_the_same_second_write_two_backups() {
    let scratch = Scratch::new();
    let place = scratch.path().join("shared");
    std::fs::create_dir(&place).unwrap();
    // Two writers backing up one data directory into a place that is
    // no one's yet: both claim it, and both have it.
    let dir = data(&scratch);
    let taken: Vec<_> = (0..2)
        .map(|n| {
            let dir = dir.clone();
            let place = place.clone();
            std::thread::spawn(move || {
                let backups = Backups::new(Some(place));
                let taken: Vec<_> = (0..10)
                    .map(|_| {
                        backups
                            .take(&dir, AT, BackupReason::OnDemand, About::default())
                            .unwrap()
                            .path
                    })
                    .collect();
                (n, taken)
            })
        })
        .collect::<Vec<_>>()
        .into_iter()
        .flat_map(|thread| thread.join().unwrap().1)
        .collect();
    let mut names: Vec<_> = taken.iter().collect();
    names.sort();
    names.dedup();
    assert_eq!(names.len(), 20);
    for backup in &taken {
        assert!(backup.join("server.db").is_file(), "{backup:?}");
    }
}

// A link is made differently on each system, and on Windows only with
// a privilege a test does not have.
#[cfg(unix)]
#[test]
fn a_place_that_has_come_to_lead_into_the_data_directory_is_refused() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let place = scratch.path().join("alias");
    std::os::unix::fs::symlink(dir.root(), &place).unwrap();
    let backups = Backups::new(Some(place.join("later")));
    std::fs::create_dir(dir.root().join("later")).unwrap();
    let refused = backups
        .take(&dir, AT, BackupReason::OnDemand, About::default())
        .unwrap_err();
    assert!(matches!(refused, BackupError::Inside(_)), "{refused}");
    assert_eq!(
        std::fs::read_dir(dir.root().join("later")).unwrap().count(),
        0
    );
}

#[test]
fn a_backup_waits_for_a_root_written_to_both_databases_and_holds_both_halves() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let server =
        ServerStore::open(&dir.server_db(), Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap();
    let (identity, _) = server.ensure_identity("desk").unwrap();
    let request = |method| WriteRequest {
        method,
        command: None,
        client: None,
    };
    let (library, _) = LibraryStore::create(
        &dir.library_db(),
        &identity,
        request("library.create"),
        |_| String::new(),
        Arc::new(SystemClock),
        Arc::new(OsEntropy),
    )
    .unwrap();
    let place = elsewhere(&scratch);
    let backups = Backups::new(Some(place));
    let (half, halfway) = std::sync::mpsc::channel();
    let (go, going) = std::sync::mpsc::channel();
    let (done, finished) = std::sync::mpsc::channel();
    let (backups, server, library, dir) = (&backups, &server, &library, &dir);
    let taken = std::thread::scope(|scope| {
        // A root is added as `sources.add` adds one: `server.db`, then
        // `library.db`. A backup is asked for between the two.
        scope.spawn(move || {
            let both = backups.writing_both();
            server.add_root("music", "/invented/music").unwrap();
            half.send(()).unwrap();
            going.recv().unwrap();
            library
                .add_source(request("sources.add"), "music", |_, _| String::new())
                .unwrap();
            drop(both);
        });
        halfway.recv().unwrap();
        scope.spawn(move || {
            let taken = backups.take(dir, AT, BackupReason::OnDemand, About::default());
            done.send(taken).unwrap();
        });
        // Given time to, the backup does not finish while the root is
        // half written: it waits for the other half. The wait proves
        // only that, and is far longer than a backup of two empty
        // databases takes.
        let early = finished.recv_timeout(std::time::Duration::from_millis(500));
        go.send(()).unwrap();
        assert!(early.is_err(), "a backup finished with a root half written");
        finished.recv().unwrap().unwrap()
    });
    let copied_server = ServerStore::open(
        &taken.path.join("server.db"),
        Arc::new(SystemClock),
        Arc::new(OsEntropy),
    )
    .unwrap();
    assert_eq!(
        copied_server.roots().unwrap(),
        [("music".to_owned(), "/invented/music".to_owned())]
    );
    let copied_library = rusqlite::Connection::open(taken.path.join("library.db")).unwrap();
    let name: String = copied_library
        .query_row("SELECT name FROM source WHERE role = 'root'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(name, "music");
}

#[cfg(feature = "portable-sync")]
#[test]
fn backup_waits_for_paired_eject_writes_under_writing_both() {
    use ritornel_engine::{Command, Fingerprint, LibraryStore, WriteRequest};

    let req = |method: &'static str| WriteRequest {
        method,
        command: None,
        client: None,
    };
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let server =
        ServerStore::open(&dir.server_db(), Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap();
    let (identity, _) = server.ensure_identity("desk").unwrap();
    let (library, _) = LibraryStore::create(
        &dir.library_db(),
        &identity,
        req("library.create"),
        |_| String::new(),
        Arc::new(SystemClock),
        Arc::new(OsEntropy),
    )
    .unwrap();
    let target_id = Id::from_bytes([0x99; 16]);
    library
        .write(req("test.target"), move |write| {
            write.connection().execute(
                "INSERT INTO device
                   (public_id, kind, family, removable, name, setup, format_json, id3v1,
                    layout, music_root, when_full, on_connect, read_plays, scrobble_plays,
                    created_at_ms, rev)
                 VALUES (?1, 'player', 'rockbox', 1, 'Player', 'ready', '{}', 0,
                         'artist_album', 'Music', 'ask', 'nothing', 0, 0, 1, ?2)",
                rusqlite::params![target_id.as_bytes(), write.rev()],
            )?;
            Ok(String::new())
        })
        .unwrap();
    let eject_cmd = Command {
        id: Id::from_bytes([0x9a; 16]),
        fingerprint: Fingerprint::of("devices.eject", b"eject"),
    };
    server
        .begin_eject(
            eject_cmd,
            "devices.eject",
            Id::from_bytes([0x9b; 16]),
            1,
            vec![target_id],
        )
        .unwrap();

    let place = elsewhere(&scratch);
    let backups = Backups::new(Some(place));
    let (half, halfway) = std::sync::mpsc::channel();
    let (go, going) = std::sync::mpsc::channel();
    let (done, finished) = std::sync::mpsc::channel();
    let (backups, server, library, dir) = (&backups, &server, &library, &dir);
    let taken = std::thread::scope(|scope| {
        scope.spawn(move || {
            let both = backups.writing_both();
            // Simulate the mid-write window between library.db and server.db.
            library.set_sync_ejected_at(&[target_id], AT).unwrap();
            half.send(()).unwrap();
            going.recv().unwrap();
            server
                .end_eject(
                    library,
                    eject_cmd,
                    Some(ritornel_engine::sync::Eject::Done),
                    Some(AT),
                )
                .unwrap();
            drop(both);
        });
        halfway.recv().unwrap();
        scope.spawn(move || {
            let taken = backups.take(dir, AT, BackupReason::OnDemand, About::default());
            done.send(taken).unwrap();
        });
        let early = finished.recv_timeout(std::time::Duration::from_millis(500));
        go.send(()).unwrap();
        assert!(
            early.is_err(),
            "a backup finished with eject state half written"
        );
        finished.recv().unwrap().unwrap()
    });

    let copied_server = ServerStore::open(
        &taken.path.join("server.db"),
        Arc::new(SystemClock),
        Arc::new(OsEntropy),
    )
    .unwrap();
    assert_eq!(
        copied_server.eject(&eject_cmd).unwrap(),
        Some(ritornel_engine::sync::Eject::Done)
    );
    let copied_library = rusqlite::Connection::open(taken.path.join("library.db")).unwrap();
    let stamped: Option<i64> = copied_library
        .query_row(
            "SELECT ejected_at_ms FROM device WHERE public_id = ?1",
            [target_id.as_bytes()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stamped, Some(AT));
}

fn backup(dir: &DataDir, place: &Path, about: About) -> Result<Taken, BackupError> {
    Backups::new(Some(place.to_owned())).take(dir, AT, BackupReason::OnDemand, about)
}

fn elsewhere(scratch: &Scratch) -> PathBuf {
    let place = scratch.path().join("elsewhere");
    std::fs::create_dir_all(&place).unwrap();
    place
}

#[test]
fn a_server_has_no_backup_without_its_own_database() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let place = elsewhere(&scratch);
    std::fs::remove_file(dir.server_db()).unwrap();
    let about = About {
        server_id: Some(Id::from_bytes([0x11; 16])),
        ..About::default()
    };
    assert!(backup(&dir, &place, about).is_err());
    assert_eq!(std::fs::read_dir(&place).unwrap().count(), 0);
}

#[test]
fn a_server_that_holds_a_library_has_no_backup_without_it() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let place = elsewhere(&scratch);
    let about = About {
        library_id: Some(Id::from_bytes([0x1b; 16])),
        ..About::default()
    };
    assert!(backup(&dir, &place, about).is_err());
    assert_eq!(std::fs::read_dir(&place).unwrap().count(), 0);
}

// A link to itself is a file whose details cannot be read, as one on a
// failing disk or in a folder closed to the server is; the link is
// made differently on each system, and on Windows only with a
// privilege a test does not have.
#[cfg(unix)]
#[test]
fn a_database_whose_details_cannot_be_read_is_no_database_that_is_not_there() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let place = elsewhere(&scratch);
    std::os::unix::fs::symlink(dir.library_db(), dir.library_db()).unwrap();
    assert!(backup(&dir, &place, About::default()).is_err());
    assert_eq!(std::fs::read_dir(&place).unwrap().count(), 0);
}

/// Gives the server in `dir` a library, and answers the server's ID and
/// the library's.
fn with_library(dir: &DataDir) -> (Id, Id) {
    let store =
        ServerStore::open(&dir.server_db(), Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap();
    let (identity, _) = store.ensure_identity("desk").unwrap();
    let (library, _) = ritornel_engine::LibraryStore::create(
        &dir.library_db(),
        &identity,
        ritornel_engine::WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        },
        |_| String::new(),
        Arc::new(SystemClock),
        Arc::new(OsEntropy),
    )
    .unwrap();
    (identity.server_id, library.library_id())
}

fn manifest_of(backup: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(backup.join("backup.json")).unwrap()).unwrap()
}

fn readme_of(backup: &Path) -> String {
    std::fs::read_to_string(backup.join("README.txt")).unwrap()
}

/// Every finished backup in `place`.
fn finished(place: &Path) -> Vec<PathBuf> {
    let mut found: Vec<_> = std::fs::read_dir(place)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("ritornel-backup-")
        })
        .collect();
    found.sort();
    found
}

/// Copies the folder `from` to `to`, everything in it, as `cp -R` does.
fn copy_all(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_all(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn server_pending() -> &'static IsPending {
    &|_, database| Ok((database == Database::Server).then_some(Pending { from: 1, to: 2 }))
}

#[test]
fn a_backup_before_a_migration_names_the_server_and_library_it_copied() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let (server, library) = with_library(&dir);
    let place = elsewhere(&scratch);
    let done = before_migrations(&dir, Some(&place), AT, server_pending(), &|_| {}).unwrap();
    let taken = done.taken.unwrap();
    let manifest = manifest_of(&taken.path);
    assert_eq!(manifest["serverId"], serde_json::to_value(server).unwrap());
    assert_eq!(
        manifest["libraryId"],
        serde_json::to_value(library).unwrap()
    );
    assert_eq!(manifest["schemas"]["server"], 1);
    let readme = readme_of(&taken.path);
    assert!(
        readme.contains(&format!("Server ID:  {server}\n")),
        "{readme}"
    );
    assert!(
        readme.contains(&format!("Library ID: {library}\n")),
        "{readme}"
    );
    assert!(
        readme.contains(&format!("\n  {}\n", dir.root().display())),
        "{readme}"
    );
}

#[test]
fn a_backup_before_a_migration_of_a_server_without_a_library_names_only_the_server() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let place = elsewhere(&scratch);
    let done = before_migrations(&dir, Some(&place), AT, server_pending(), &|_| {}).unwrap();
    let taken = done.taken.unwrap();
    let manifest = manifest_of(&taken.path);
    assert!(manifest["serverId"].is_string(), "{manifest}");
    assert!(manifest["libraryId"].is_null(), "{manifest}");
    let readme = readme_of(&taken.path);
    assert!(readme.contains("Server ID:  "), "{readme}");
    assert!(!readme.contains("Library ID"), "{readme}");

    // With neither database there to read, it names neither, and the
    // migration is not stopped.
    let bare = Scratch::new();
    let dir = DataDir::prepare(bare.path().join("data")).unwrap();
    std::fs::remove_file(dir.server_db()).unwrap();
    std::fs::write(dir.library_db(), b"").unwrap();
    let done = before_migrations(&dir, Some(&place), AT, server_pending(), &|_| {}).unwrap();
    // That one is another data directory's, so it is kept beside the
    // data.
    assert!(done.taken.is_none());
    let kept = finished(&dir.backups());
    assert_eq!(kept.len(), 1);
    let manifest = manifest_of(&kept[0]);
    assert!(manifest["serverId"].is_null(), "{manifest}");
    assert!(manifest["libraryId"].is_null(), "{manifest}");
    assert!(!readme_of(&kept[0]).contains(" ID: "));
}

#[test]
fn a_copy_of_a_data_directory_writes_no_backup_into_the_backup_folder_of_what_it_copied() {
    let scratch = Scratch::new();
    let original = data(&scratch);
    let (server, library) = with_library(&original);
    let place = elsewhere(&scratch);
    std::fs::write(
        original.config_toml(),
        format!("backup_dir = {:?}\n", place.to_str().unwrap()),
    )
    .unwrap();
    let first = backup(&original, &place, About::default()).unwrap();
    let marker = std::fs::read_to_string(place.join(OWNER_FILE)).unwrap();
    assert_eq!(
        marker.lines().next().unwrap(),
        plain_path(&resolved(original.root())).to_string_lossy()
    );
    crate::platform::assert_private_mode(&place.join(OWNER_FILE));

    // `cp -R`: the same settings, and so the same backup folder, and
    // the same server and library.
    let trial = scratch.path().join("trial");
    copy_all(original.root(), &trial);
    let copy = DataDir::prepare(trial).unwrap();
    assert_eq!(recorded(&copy.server_db(), Database::Server), Some(server));
    assert_eq!(
        recorded(&copy.library_db(), Database::Library),
        Some(library)
    );

    // Before a migration, its copy is kept in its own data directory,
    // and the backup folder is not written.
    let done = before_migrations(&copy, Some(&place), AT, server_pending(), &|_| {}).unwrap();
    assert!(done.taken.is_none());
    let failed = done.failed.unwrap();
    assert!(
        failed.contains("holds the backups of the data directory"),
        "{failed}"
    );
    assert!(failed.contains("--backup-dir"), "{failed}");
    assert!(failed.contains(OWNER_FILE), "{failed}");
    assert_eq!(finished(&place), std::slice::from_ref(&first.path));
    let kept = finished(&copy.backups());
    assert_eq!(kept.len(), 1);
    assert_eq!(
        manifest_of(&kept[0])["libraryId"],
        serde_json::to_value(library).unwrap()
    );

    // Asked for, a backup is refused, and it says what to do.
    let refused = backup(&copy, &place, About::default()).unwrap_err();
    let BackupError::Foreign { owner, ours, .. } = &refused else {
        panic!("{refused}");
    };
    assert!(same_dir(owner, &resolved(original.root())), "{refused}");
    assert_eq!(ours, &resolved(copy.root()));
    assert_eq!(finished(&place), std::slice::from_ref(&first.path));

    // The original goes on backing up there.
    let second = backup(&original, &place, About::default()).unwrap();
    assert_eq!(finished(&place), [first.path, second.path]);
}

#[test]
fn a_backup_folder_older_versions_wrote_to_belongs_to_its_earliest_backup() {
    let scratch = Scratch::new();
    let original = data(&scratch);
    let place = elsewhere(&scratch);
    let other = Scratch::new();
    let copy = data(&other);
    // As older versions left it: no file naming its data directory, a
    // backup of the original, and a later one a copy wrote there.
    // The copy's sorts first by name, as an on-demand backup sorts
    // before one taken before a migration in the same second, but it
    // was taken later.
    legacy(
        &place,
        "ritornel-backup-2025-01-01-000000",
        json!({ "takenAtMs": 2_000, "from": copy.root() }),
    );
    legacy(
        &place,
        "ritornel-backup-2025-01-01-000000-before-migration",
        json!({ "takenAtMs": 1_000, "from": original.root() }),
    );
    let refused = backup(&copy, &place, About::default()).unwrap_err();
    assert!(matches!(refused, BackupError::Foreign { .. }), "{refused}");
    assert!(!place.join(OWNER_FILE).exists());

    let taken = backup(&original, &place, About::default()).unwrap();
    assert!(taken.path.join("server.db").is_file());
    // From then on the file names it.
    let marker = std::fs::read_to_string(place.join(OWNER_FILE)).unwrap();
    assert!(same_dir(
        Path::new(marker.lines().next().unwrap()),
        &resolved(original.root())
    ));
    assert!(matches!(
        backup(&copy, &place, About::default()),
        Err(BackupError::Foreign { .. })
    ));
}

/// A backup as an older version left it, with only `manifest` in it.
fn legacy(place: &Path, name: &str, manifest: serde_json::Value) {
    std::fs::create_dir(place.join(name)).unwrap();
    std::fs::write(
        place.join(name).join("backup.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
}

#[test]
fn two_data_directories_racing_for_an_empty_backup_folder_leave_it_one_owner() {
    for _ in 0..20 {
        let scratch = Scratch::new();
        let place = elsewhere(&scratch);
        let dirs = [
            DataDir::prepare(scratch.path().join("one")).unwrap(),
            DataDir::prepare(scratch.path().join("two")).unwrap(),
        ];
        for dir in &dirs {
            ServerStore::open(&dir.server_db(), Arc::new(SystemClock), Arc::new(OsEntropy))
                .unwrap()
                .ensure_identity("desk")
                .unwrap();
        }
        let start = Arc::new(std::sync::Barrier::new(2));
        let done: Vec<_> = dirs
            .iter()
            .cloned()
            .map(|dir| {
                let (place, start) = (place.clone(), start.clone());
                std::thread::spawn(move || {
                    start.wait();
                    let done = backup(&dir, &place, About::default());
                    (dir.root().to_owned(), done)
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect();
        let won: Vec<_> = done.iter().filter(|(_, done)| done.is_ok()).collect();
        assert_eq!(won.len(), 1, "{done:?}");
        let (winner, _) = won[0];
        for (_, lost) in done.iter().filter(|(_, done)| done.is_err()) {
            assert!(matches!(lost, Err(BackupError::Foreign { .. })), "{lost:?}");
        }
        // Only the winner's backup is there, and the folder is its.
        let backups = finished(&place);
        assert_eq!(backups.len(), 1);
        assert_eq!(manifest_of(&backups[0])["from"], winner.to_str().unwrap());
        assert!(matches!(
            owner(&place).unwrap(),
            Owner::Named(owner) if same_dir(&owner, &resolved(winner))
        ));
    }
}

#[test]
fn a_first_backup_that_fails_leaves_the_folder_no_ones() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let place = elsewhere(&scratch);
    std::fs::remove_file(dir.server_db()).unwrap();
    let about = About {
        server_id: Some(Id::from_bytes([0x11; 16])),
        ..About::default()
    };
    assert!(backup(&dir, &place, about).is_err());
    assert_eq!(std::fs::read_dir(&place).unwrap().count(), 0);
    // So another data directory may still have it.
    let other = Scratch::new();
    backup(&data(&other), &place, About::default()).unwrap();
}

#[test]
fn a_backup_folder_older_versions_wrote_to_is_written_to_by_none_while_its_owner_is_in_doubt() {
    let scratch = Scratch::new();
    let original = data(&scratch);
    let other = Scratch::new();
    let copy = data(&other);
    let earliest = "ritornel-backup-2025-01-01-000000";
    type Make<'a> = Box<dyn Fn(&Path) + 'a>;
    let cases: Vec<(&str, Make<'_>)> = vec![
        (
            "cannot read backup.json",
            Box::new(|place| std::fs::create_dir(place.join(earliest)).unwrap()),
        ),
        (
            "is not JSON",
            Box::new(|place| {
                std::fs::create_dir(place.join(earliest)).unwrap();
                std::fs::write(place.join(earliest).join("backup.json"), b"{ not").unwrap();
            }),
        ),
        (
            "does not say when",
            Box::new(|place| legacy(place, earliest, json!({ "from": original.root() }))),
        ),
        (
            "does not name the data directory",
            Box::new(|place| {
                legacy(place, earliest, json!({ "takenAtMs": 1_000, "from": "" }));
            }),
        ),
        (
            "does not name the data directory",
            Box::new(|place| {
                legacy(
                    place,
                    earliest,
                    json!({ "takenAtMs": 1_000, "from": "relative/data" }),
                );
            }),
        ),
        (
            "same moment from different data directories",
            Box::new(|place| {
                legacy(
                    place,
                    earliest,
                    json!({ "takenAtMs": 1_000, "from": original.root() }),
                );
                legacy(
                    place,
                    "ritornel-backup-2025-01-01-000000-2",
                    json!({ "takenAtMs": 1_000, "from": copy.root() }),
                );
            }),
        ),
    ];
    for (why, make) in cases {
        let folder = Scratch::new();
        let place = elsewhere(&folder);
        // A backup of the original, after the one in doubt.
        legacy(
            &place,
            "ritornel-backup-2025-06-01-000000",
            json!({ "takenAtMs": 9_000, "from": original.root() }),
        );
        make(&place);
        let before = std::fs::read_dir(&place).unwrap().count();
        for dir in [&original, &copy] {
            let refused = backup(dir, &place, About::default()).unwrap_err();
            assert!(
                matches!(refused, BackupError::Unclear { .. }),
                "{why}: {refused}"
            );
            assert!(refused.to_string().contains(why), "{refused}");
            assert!(refused.to_string().contains(OWNER_FILE), "{refused}");
        }
        assert_eq!(std::fs::read_dir(&place).unwrap().count(), before, "{why}");
    }
}

#[test]
fn a_file_that_names_no_absolute_data_directory_is_written_past_by_none() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let cases: [(&[u8], &str); 4] = [
        (b"\nsomething\n", "names no data directory"),
        (b"   \r\n", "names no data directory"),
        (b"relative/data\n", "not an absolute path"),
        (b"/data/\xff\xfe\n", "not UTF-8"),
    ];
    for (text, why) in cases {
        let folder = Scratch::new();
        let place = elsewhere(&folder);
        std::fs::write(place.join(OWNER_FILE), text).unwrap();
        let refused = backup(&dir, &place, About::default()).unwrap_err();
        assert!(matches!(refused, BackupError::Unclear { .. }), "{refused}");
        assert!(refused.to_string().contains(why), "{refused}");
        assert!(finished(&place).is_empty());
        assert_eq!(std::fs::read(place.join(OWNER_FILE)).unwrap(), text);
    }

    // Nor one that is a folder.
    let folder = Scratch::new();
    let place = elsewhere(&folder);
    std::fs::create_dir(place.join(OWNER_FILE)).unwrap();
    let refused = backup(&dir, &place, About::default()).unwrap_err();
    assert!(
        refused.to_string().contains("not a plain file"),
        "{refused}"
    );
}

// A link is made differently on each system, and on Windows only with
// a privilege a test does not have.
#[cfg(unix)]
#[test]
fn a_file_naming_the_owner_that_is_a_link_is_written_past_by_none() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let place = elsewhere(&scratch);
    // Even one that leads nowhere, which reading would take for no
    // file at all.
    std::os::unix::fs::symlink(scratch.path().join("nowhere"), place.join(OWNER_FILE)).unwrap();
    let refused = backup(&dir, &place, About::default()).unwrap_err();
    assert!(
        refused.to_string().contains("not a plain file"),
        "{refused}"
    );
    assert!(finished(&place).is_empty());
    assert!(!scratch.path().join("nowhere").exists());

    // Nor, with no such file, one whose backup is a link that leads
    // nowhere.
    let older = Scratch::new();
    let place = elsewhere(&older);
    std::os::unix::fs::symlink(
        older.path().join("nowhere"),
        place.join("ritornel-backup-2025-01-01-000000"),
    )
    .unwrap();
    let refused = backup(&dir, &place, About::default()).unwrap_err();
    assert!(matches!(refused, BackupError::Unclear { .. }), "{refused}");
    assert!(!place.join(OWNER_FILE).exists());
}

// A link is made differently on each system, and on Windows only with
// a privilege a test does not have.
#[cfg(unix)]
#[test]
fn a_way_back_that_leads_out_of_the_data_directory_is_not_written_through() {
    let scratch = Scratch::new();
    let original = data(&scratch);
    let place = elsewhere(&scratch);
    backup(&original, &place, About::default()).unwrap();
    let other = Scratch::new();
    let copy = data(&other);
    // The copy's `backups/` leads to the folder it is refused.
    std::os::unix::fs::symlink(&place, copy.backups()).unwrap();
    let Err(error) = before_migrations(&copy, Some(&place), AT, server_pending(), &|_| {}) else {
        panic!("migrated through a link out of the data directory");
    };
    assert!(
        error
            .to_string()
            .contains("leads out of the data directory"),
        "{error}"
    );
    assert_eq!(finished(&place).len(), 1);
    assert!(before_migrations(&copy, None, AT, server_pending(), &|_| {}).is_err());
    assert_eq!(finished(&place).len(), 1);

    // Nor one that leads nowhere, which would be made where it leads.
    let nowhere = other.path().join("nowhere");
    std::fs::remove_file(copy.backups()).unwrap();
    std::os::unix::fs::symlink(&nowhere, copy.backups()).unwrap();
    assert!(before_migrations(&copy, None, AT, server_pending(), &|_| {}).is_err());
    assert!(!nowhere.exists());
}

#[test]
fn a_data_directory_restored_where_it_was_backs_up_where_it_did() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    with_library(&dir);
    let place = elsewhere(&scratch);
    let taken = backup(&dir, &place, About::default()).unwrap();

    // Lost, and put back from the backup into an empty data directory
    // at the same path.
    std::fs::remove_dir_all(dir.root()).unwrap();
    std::fs::create_dir(dir.root()).unwrap();
    for name in ["server.db", "library.db"] {
        std::fs::copy(taken.path.join(name), dir.root().join(name)).unwrap();
    }
    let restored = DataDir::prepare(dir.root().to_owned()).unwrap();
    let again = backup(&restored, &place, About::default()).unwrap();
    assert_eq!(finished(&place), [taken.path.clone(), again.path]);

    // Put back somewhere else, it is a data directory of its own
    // until the file says it replaces the one before.
    let moved = scratch.path().join("moved");
    std::fs::create_dir(&moved).unwrap();
    for name in ["server.db", "library.db"] {
        std::fs::copy(taken.path.join(name), moved.join(name)).unwrap();
    }
    let moved = DataDir::prepare(moved).unwrap();
    let refused = backup(&moved, &place, About::default()).unwrap_err();
    assert!(matches!(refused, BackupError::Foreign { .. }), "{refused}");
    let readme = readme_of(&taken.path);
    assert!(readme.contains(OWNER_FILE), "{readme}");
    // As an editor may save it.
    std::fs::write(
        place.join(OWNER_FILE),
        format!("\u{feff}{}\r\n", moved.root().display()),
    )
    .unwrap();
    backup(&moved, &place, About::default()).unwrap();
    assert!(matches!(
        backup(&restored, &place, About::default()),
        Err(BackupError::Foreign { .. })
    ));
}

// A link is made differently on each system, and on Windows only with
// a privilege a test does not have.
#[cfg(unix)]
#[test]
fn a_data_directory_and_a_backup_folder_are_the_same_by_any_link_to_them() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let place = elsewhere(&scratch);
    let by_link = scratch.path().join("data-link");
    std::os::unix::fs::symlink(dir.root(), &by_link).unwrap();
    let place_by_link = scratch.path().join("elsewhere-link");
    std::os::unix::fs::symlink(&place, &place_by_link).unwrap();

    // Marked by a server on the link.
    let linked = DataDir::prepare(by_link.clone()).unwrap();
    backup(&linked, &place_by_link, About::default()).unwrap();
    // Known by the server on the folder itself, by either path.
    backup(&dir, &place, About::default()).unwrap();
    backup(&dir, &place_by_link, About::default()).unwrap();
    // And with a trailing separator.
    let trailing = PathBuf::from(format!("{}/", dir.root().display()));
    backup(
        &DataDir::prepare(trailing).unwrap(),
        &place,
        About::default(),
    )
    .unwrap();
    assert_eq!(finished(&place).len(), 4);

    // A backup older versions wrote from the link is the folder's too.
    let older = Scratch::new();
    let place = elsewhere(&older);
    legacy(
        &place,
        "ritornel-backup-2025-01-01-000000",
        json!({ "takenAtMs": 1_000, "from": by_link }),
    );
    backup(&dir, &place, About::default()).unwrap();
}

#[test]
fn a_settings_file_only_its_owner_may_change_is_copied_all_the_same() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let place = elsewhere(&scratch);
    std::fs::write(dir.config_toml(), "log_level = \"warn\"\n").unwrap();
    let mut read_only = std::fs::metadata(dir.config_toml()).unwrap().permissions();
    read_only.set_readonly(true);
    std::fs::set_permissions(dir.config_toml(), read_only).unwrap();
    let taken = backup(&dir, &place, About::default()).unwrap();
    assert_eq!(
        std::fs::read_to_string(taken.path.join("config.toml")).unwrap(),
        "log_level = \"warn\"\n"
    );
}

#[test]
fn every_file_of_a_backup_is_its_owners_alone() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let place = elsewhere(&scratch);
    std::fs::write(dir.config_toml(), "log_level = \"warn\"\n").unwrap();
    let taken = backup(&dir, &place, About::default()).unwrap();
    crate::platform::assert_private_mode(&taken.path);
    for name in ["server.db", "config.toml", "backup.json", "README.txt"] {
        crate::platform::assert_private_mode(&taken.path.join(name));
    }
}

#[test]
fn with_neither_place_to_copy_to_no_migration_is_run() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    // The named folder is not there, and where the way back would go
    // is a file.
    std::fs::write(dir.backups(), b"").unwrap();
    let pending: &IsPending =
        &|_, database| Ok((database == Database::Server).then_some(Pending { from: 1, to: 2 }));
    assert!(
        before_migrations(
            &dir,
            Some(&scratch.path().join("unplugged")),
            AT,
            pending,
            &|_| {}
        )
        .is_err()
    );
}

#[test]
fn a_place_that_is_not_there_is_never_made() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let place = scratch.path().join("Volumes/Unplugged/Backups");
    let backups = Backups::new(Some(place.clone()));
    let refused = backups
        .take(&dir, AT, BackupReason::OnDemand, About::default())
        .unwrap_err();
    assert!(matches!(&refused, BackupError::Missing(path) if *path == place));
    assert!(!scratch.path().join("Volumes").exists());
}

#[test]
fn the_copy_and_then_the_migration_are_said_as_they_come() {
    let pending: &IsPending =
        &|_, database| Ok((database == Database::Server).then_some(Pending { from: 1, to: 2 }));
    let none: &IsPending = &|_, _| Ok(None);
    let said = |place: Option<&Path>, pending: &IsPending| {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let steps = std::cell::RefCell::new(Vec::new());
        let done = before_migrations(&dir, place, AT, pending, &|step| {
            steps.borrow_mut().push(step);
        });
        (done.is_ok(), steps.into_inner())
    };
    let scratch = Scratch::new();
    let place = scratch.path().join("elsewhere");
    std::fs::create_dir(&place).unwrap();
    assert_eq!(said(Some(&place), none), (true, vec![]));
    let both = vec![Preparing::Backup, Preparing::Migration];
    assert_eq!(said(Some(&place), pending), (true, both.clone()));
    assert_eq!(said(None, pending), (true, both));
}

#[test]
fn a_migration_is_copied_for_first_to_the_place_or_else_into_the_data_directory() {
    let pending: &dyn Fn(&Path, Database) -> _ =
        &|_, database| Ok((database == Database::Server).then_some(Pending { from: 1, to: 2 }));
    let none: &IsPending = &|_, _| Ok(None);

    // Nothing to migrate: nothing is copied.
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let place = scratch.path().join("elsewhere");
    std::fs::create_dir(&place).unwrap();
    let done = before_migrations(&dir, Some(&place), AT, none, &|_| {}).unwrap();
    assert!(done.taken.is_none() && done.failed.is_none());
    assert_eq!(std::fs::read_dir(&place).unwrap().count(), 0);

    // A place named: the backup goes there, and nothing beside the data.
    let done = before_migrations(&dir, Some(&place), AT, pending, &|_| {}).unwrap();
    assert_eq!(
        done.taken.unwrap().path,
        place.join("ritornel-backup-2025-11-21-170102-before-migration")
    );
    assert!(!dir.backups().exists());

    migrations_finished(&dir);
    // None named: the way back is kept in the data directory, and it
    // is not a backup.
    let done = before_migrations(&dir, None, AT, pending, &|_| {}).unwrap();
    assert!(done.taken.is_none() && done.failed.is_none());
    assert!(
        dir.backups()
            .join("ritornel-backup-2025-11-21-170102-before-migration/server.db")
            .is_file()
    );

    migrations_finished(&dir);
    // A place that cannot be written: the way back is kept all the
    // same, and the failure is said.
    let unplugged = scratch.path().join("unplugged");
    let done = before_migrations(&dir, Some(&unplugged), AT, pending, &|_| {}).unwrap();
    assert!(done.taken.is_none());
    assert!(done.failed.unwrap().contains("is not there"));
    assert!(
        dir.backups()
            .join("ritornel-backup-2025-11-21-170102-before-migration-2/server.db")
            .is_file()
    );
}

#[test]
fn owned_folder_pruning_preserves_siblings_foreign_backups() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let other = DataDir::prepare(scratch.path().join("other-data")).unwrap();
    let place = elsewhere(&scratch);
    let backups = Backups::new(Some(place.clone()));

    let mut taken = Vec::new();
    for i in 0..4_i64 {
        taken.push(
            backups
                .take(
                    &dir,
                    AT + i * 2_000,
                    BackupReason::OnDemand,
                    About::default(),
                )
                .unwrap()
                .path,
        );
    }
    // Add sibling non-backup file, partial folder, before-migration copy, and foreign backup.
    let sibling_file = place.join("operator-notes.txt");
    std::fs::write(&sibling_file, b"keep me").unwrap();
    let partial_dir = place.join(".ritornel-backup-2025-11-21-170102.partial");
    std::fs::create_dir(&partial_dir).unwrap();
    let pre_mig = before_migrations(&dir, Some(&place), AT + 1_000, server_pending(), &|_| {})
        .unwrap()
        .taken
        .unwrap()
        .path;
    let foreign_backup = place.join("ritornel-backup-2024-01-01-000000");
    std::fs::create_dir(&foreign_backup).unwrap();
    std::fs::write(
        foreign_backup.join("backup.json"),
        serde_json::to_vec(&json!({
            "format": "ritornel-backup",
            "reason": "on_demand",
            "takenAtMs": 1_000_i64,
            "from": other.root().to_string_lossy(),
        }))
        .unwrap(),
    )
    .unwrap();

    let removed = prune(&place, dir.root(), 2, None).unwrap();
    assert_eq!(removed, 2);
    assert!(!taken[0].exists());
    assert!(!taken[1].exists());
    assert!(taken[2].is_dir());
    assert!(taken[3].is_dir());
    assert!(sibling_file.is_file());
    assert!(partial_dir.is_dir());
    assert!(pre_mig.is_dir());
    assert!(foreign_backup.is_dir());
    assert!(place.join(OWNER_FILE).is_file());

    // Pruning with a different data directory is refused and deletes nothing.
    let err = prune(&place, other.root(), 0, None).unwrap_err();
    assert!(matches!(err, BackupError::Foreign { .. }));
    assert!(taken[2].is_dir());
    assert!(taken[3].is_dir());

    // A backup directory with a subdirectory named README.txt is never pruned recursively.
    let weird = place.join("ritornel-backup-2023-01-01-000000");
    std::fs::create_dir_all(weird.join("README.txt").join("nested")).unwrap();
    std::fs::write(weird.join("server.db"), b"").unwrap();
    std::fs::write(
        weird.join("backup.json"),
        serde_json::to_vec(&json!({
            "format": "ritornel-backup",
            "reason": "on_demand",
            "takenAtMs": 1_000_i64,
            "files": ["server.db"],
            "from": dir.root().to_string_lossy(),
        }))
        .unwrap(),
    )
    .unwrap();
    // Incomplete backup (missing declared library.db on disk) never displaces a healthy backup.
    let incomplete = place.join("ritornel-backup-2023-02-02-000000");
    std::fs::create_dir(&incomplete).unwrap();
    std::fs::write(incomplete.join("server.db"), b"").unwrap();
    std::fs::write(
        incomplete.join("backup.json"),
        serde_json::to_vec(&json!({
            "format": "ritornel-backup",
            "reason": "on_demand",
            "takenAtMs": 2_000_i64,
            "files": ["server.db", "library.db"],
            "from": dir.root().to_string_lossy(),
        }))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(prune(&place, dir.root(), 1, None).unwrap(), 1);
    assert!(incomplete.is_dir());
    assert!(weird.join("README.txt").join("nested").is_dir());
    assert!(!taken[2].exists());
    assert!(taken[3].is_dir());

    // Pruning excludes the just-written backup even if the clock stepped backward.
    let backdated = Backups::new(Some(place.clone()))
        .take(&dir, 500, BackupReason::OnDemand, About::default())
        .unwrap()
        .path;
    assert!(backdated.is_dir());
    assert_eq!(prune(&place, dir.root(), 1, Some(&backdated)).unwrap(), 1);
    assert!(backdated.is_dir());

    // Pruning an unowned folder (Unknown or Inferred without OWNER_FILE) is safe.
    let unknown = scratch.path().join("unknown-place");
    std::fs::create_dir(&unknown).unwrap();
    let unrelated = unknown.join("notes.txt");
    std::fs::write(&unrelated, b"keep").unwrap();
    assert_eq!(prune(&unknown, dir.root(), 0, None).unwrap(), 0);
    assert!(unrelated.is_file());
    let legacy = unknown.join("ritornel-backup-2025-01-01-000000");
    std::fs::create_dir(&legacy).unwrap();
    std::fs::write(
        legacy.join("backup.json"),
        serde_json::to_vec(&json!({
            "format": "ritornel-backup",
            "reason": "on_demand",
            "takenAtMs": 1_000_i64,
            "from": dir.root().to_string_lossy(),
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(matches!(
        prune(&unknown, dir.root(), 0, None),
        Err(BackupError::Unclear { .. })
    ));
    assert!(legacy.is_dir());
}

#[test]
fn on_demand_backup_is_durable_only_with_digests_without_lastfm_secrets() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let (server_id, library_id) = with_library(&dir);
    let fake_key = "test_key_never_copied_123";
    let fake_secret = "test_secret_never_copied_456";
    std::fs::write(
        dir.root().join("lastfm.env"),
        format!("SCROBL_API_KEY={fake_key}\nSCROBL_API_SECRET={fake_secret}\n"),
    )
    .unwrap();
    crate::platform::close_to_others(&dir.root().join("lastfm.env")).unwrap();

    {
        let server_conn = rusqlite::Connection::open(dir.server_db()).unwrap();
        server_conn
            .execute(
                "INSERT INTO transcode_entry
                   (cache_key, present, codec, size_bytes, file_hash, sampled_hash,
                    created_at_ms, last_used_at_ms)
                 VALUES ('0000000000000000000000000000000000000000000000000000000000000001',
                         1, 'opus', 123, zeroblob(32), zeroblob(32), 1, 1)",
                [],
            )
            .unwrap();
        server_conn
            .execute(
                "INSERT INTO service_session
                   (service, service_account_uuid, account_name, secret_session_key,
                    subscriber, signed_in_at_ms, scrobble_from_ms, sign_in_again)
                 VALUES ('lastfm', zeroblob(16), 'testuser', 'sk', 0, 100, 200, 0)",
                [],
            )
            .unwrap();
    }
    {
        let library = LibraryStore::open(
            &dir.library_db(),
            server_id,
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .unwrap();
        library
            .history()
            .ensure_service_account("lastfm", "testuser", None)
            .unwrap();
        library.close().unwrap();
    }

    let place = elsewhere(&scratch);
    let about = About {
        server_id: Some(server_id),
        library_id: Some(library_id),
        server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
        library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
    };
    let taken = Backups::new(Some(place))
        .take(&dir, AT, BackupReason::OnDemand, about)
        .unwrap();

    assert!(!taken.path.join("lastfm.env").exists());
    for entry in std::fs::read_dir(&taken.path).unwrap() {
        let bytes = std::fs::read(entry.unwrap().path()).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains(fake_key));
        assert!(!text.contains(fake_secret));
    }

    let manifest = manifest_of(&taken.path);
    assert!(manifest["digests"]["server.db"].is_string());
    assert!(manifest["digests"]["library.db"].is_string());
    assert!(manifest["canonicalFrom"].is_string());
    let readme = readme_of(&taken.path);
    assert!(readme.contains("SCROBL_API_KEY"));
    assert!(readme.contains("SCROBL_API_SECRET"));
    assert!(readme.contains("lastfm.env"));

    let b_server = rusqlite::Connection::open(taken.path.join("server.db")).unwrap();
    let tx_count: i64 = b_server
        .query_row("SELECT count(*) FROM transcode_entry", [], |r| r.get(0))
        .unwrap();
    assert_eq!(tx_count, 0);
    let scrobble_from: Option<i64> = b_server
        .query_row(
            "SELECT scrobble_from_ms FROM service_session WHERE service = 'lastfm'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(scrobble_from, None);

    let b_lib = rusqlite::Connection::open(taken.path.join("library.db")).unwrap();
    for t in ritornel_store::LIBRARY_TABLES
        .iter()
        .filter(|t| !t.backup)
        .map(|t| t.name)
        .chain(std::iter::once("search_text"))
    {
        let exists: bool = b_lib
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE name = ?1)",
                [t],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!exists, "derived table {t} must be omitted from backup");
    }
    let held: String = b_lib
        .query_row(
            "SELECT value_json FROM library_setting WHERE key = 'scrobbling.held_until_import'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(held.contains(&AT.to_string()));
}

#[test]
fn backup_rejects_config_toml_aliasing_lastfm_env() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let (server_id, library_id) = with_library(&dir);
    let lfm = dir.root().join("lastfm.env");
    std::fs::write(&lfm, "SCROBL_API_KEY=k\nSCROBL_API_SECRET=s\n").unwrap();
    std::fs::hard_link(&lfm, dir.config_toml()).unwrap();
    let place = elsewhere(&scratch);
    let about = About {
        server_id: Some(server_id),
        library_id: Some(library_id),
        server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
        library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
    };
    let err = Backups::new(Some(place))
        .take(&dir, AT, BackupReason::OnDemand, about)
        .unwrap_err();
    assert!(
        matches!(err, BackupError::Io { doing: "copy", .. }),
        "{err}"
    );
}

#[test]
fn restore_rejects_wrong_reason_schema_mismatch_or_missing_digests() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let (server_id, library_id) = with_library(&dir);
    let place = elsewhere(&scratch);
    let about = About {
        server_id: Some(server_id),
        library_id: Some(library_id),
        server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
        library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
    };
    let taken = Backups::new(Some(place))
        .take(&dir, AT, BackupReason::OnDemand, about)
        .unwrap();
    let (mut out, mut err) = (Vec::new(), Vec::new());

    for mutate in [
        |m: &mut Value| m["reason"] = json!("before_migration"),
        |m: &mut Value| m["schemas"]["server"] = json!(999_999),
        |m: &mut Value| m["schemas"]["catalog"] = json!(999_999),
        |m: &mut Value| m["schemas"]["resolver"] = json!(999_999),
        |m: &mut Value| m["schemas"]["normalizer"] = json!(999_999),
        |m: &mut Value| m["schemas"]["extractor"] = json!(999_999),
        |m: &mut Value| {
            m.as_object_mut().unwrap().remove("digests");
        },
    ] {
        let copy = scratch.path().join("mutated");
        let _ = std::fs::remove_dir_all(&copy);
        copy_all(&taken.path, &copy);
        let mut m = manifest_of(&copy);
        mutate(&mut m);
        std::fs::write(copy.join("backup.json"), serde_json::to_vec(&m).unwrap()).unwrap();
        let target = scratch.path().join("target");
        assert!(restore(&copy, Some(&target), &|_| None, &mut out, &mut err).is_err());
        assert!(!target.exists());
    }
}

#[test]
fn loser_restore_lock_does_not_unlink_winner_lock() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let (server_id, library_id) = with_library(&dir);
    let place = elsewhere(&scratch);
    let about = About {
        server_id: Some(server_id),
        library_id: Some(library_id),
        server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
        library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
    };
    let taken = Backups::new(Some(place))
        .take(&dir, AT, BackupReason::OnDemand, about)
        .unwrap();

    let target = scratch.path().join("locked-target");
    let lock_path = restore_lock_path(&target).unwrap();
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true);
    crate::platform::create_owner_only(&mut opts);
    let held = opts.open(&lock_path).unwrap();
    assert!(take_lock(&held).unwrap());

    let (mut out, mut err) = (Vec::new(), Vec::new());
    let res = restore(&taken.path, Some(&target), &|_| None, &mut out, &mut err);
    assert!(matches!(res, Err(crate::Error::InUse { .. })), "{res:?}");
    assert!(lock_path.exists(), "loser must not unlink winner's lock");
}

#[cfg(unix)]
#[test]
fn backup_allows_symlinked_config_toml_and_rejects_lastfm_env_symlink_alias() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let scratch = Scratch::new();
    let dir = data(&scratch);
    let (server_id, library_id) = with_library(&dir);
    let external = scratch.path().join("dotfiles-config.toml");
    std::fs::write(&external, "port = 4040\n").unwrap();
    symlink(&external, dir.config_toml()).unwrap();

    let place = elsewhere(&scratch);
    let pre = before_migrations(&dir, Some(&place), AT - 1_000, server_pending(), &|_| {})
        .unwrap()
        .taken
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(pre.path.join("config.toml")).unwrap(),
        "port = 4040\n"
    );
    let about = About {
        server_id: Some(server_id),
        library_id: Some(library_id),
        server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
        library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
    };
    let taken = Backups::new(Some(place.clone()))
        .take(&dir, AT, BackupReason::OnDemand, about)
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(taken.path.join("config.toml")).unwrap(),
        "port = 4040\n"
    );

    let target = scratch.path().join("restored-symlink-cfg");
    let (mut out, mut err) = (Vec::new(), Vec::new());
    restore(&taken.path, Some(&target), &|_| None, &mut out, &mut err).unwrap();
    let dir_mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700);
    for f in ["server.db", "library.db", "config.toml"] {
        let f_mode = std::fs::metadata(target.join(f))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(f_mode, 0o600, "{f} must be mode 0600");
    }

    // Reject symlink from lastfm.env -> config.toml as well as config.toml -> lastfm.env.
    symlink(dir.config_toml(), dir.root().join("lastfm.env")).unwrap();
    let err = Backups::new(Some(place))
        .take(&dir, AT + 1_000, BackupReason::OnDemand, about)
        .unwrap_err();
    assert!(
        matches!(err, BackupError::Io { doing: "copy", .. }),
        "{err}"
    );
}

#[test]
fn non_empty_target_does_not_sweep_and_sweep_ignores_non_restore_partial_entries() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let (server_id, library_id) = with_library(&dir);
    let place = elsewhere(&scratch);
    let about = About {
        server_id: Some(server_id),
        library_id: Some(library_id),
        server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
        library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
    };
    let taken = Backups::new(Some(place))
        .take(&dir, AT, BackupReason::OnDemand, about)
        .unwrap();

    let target = scratch.path().join("target-dir");
    std::fs::create_dir(&target).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::fs::write(target.join("sentinel.txt"), "keep").unwrap();
    let (_, tag) = restore_lock_tag(&target).unwrap();
    let lock_path = restore_lock_path(&target).unwrap();

    let abandoned_name = format!(".ritornel-restore-{tag}.partial");
    let abandoned = scratch.path().join(&abandoned_name);
    std::fs::create_dir(&abandoned).unwrap();
    std::fs::write(abandoned.join("server.db"), b"stale").unwrap();
    std::fs::write(&lock_path, b"do-not-truncate").unwrap();

    let regular_partial = scratch
        .path()
        .join(format!(".ritornel-restore-{tag}-notes.partial"));
    std::fs::write(&regular_partial, b"user note").unwrap();

    // Unrelated dir with config.toml must stay untouched.
    let foreign_dir = scratch
        .path()
        .join(format!(".ritornel-restore-{tag}-other.partial"));
    std::fs::create_dir(&foreign_dir).unwrap();
    std::fs::write(foreign_dir.join("config.toml"), b"port = 9999\n").unwrap();

    let (mut out, mut err) = (Vec::new(), Vec::new());
    assert!(restore(&taken.path, Some(&target), &|_| None, &mut out, &mut err).is_err());
    assert!(abandoned.exists(), "refused target must not sweep anything");
    assert!(regular_partial.exists());
    assert!(foreign_dir.join("config.toml").exists());

    // Emptying target allows restore into existing empty target without truncating lock file.
    std::fs::remove_file(target.join("sentinel.txt")).unwrap();
    restore(&taken.path, Some(&target), &|_| None, &mut out, &mut err).unwrap();
    assert!(!abandoned.exists(), "stale staging dir swept");
    assert!(regular_partial.exists(), "regular sibling file preserved");
    assert!(
        foreign_dir.join("config.toml").exists(),
        "unrelated dir preserved"
    );
    assert!(target.join("server.db").exists());
    assert_eq!(std::fs::read(&lock_path).unwrap(), b"do-not-truncate");
}

#[test]
fn restore_rejects_unsupported_manifest_version() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let (server_id, library_id) = with_library(&dir);
    let place = elsewhere(&scratch);
    let about = About {
        server_id: Some(server_id),
        library_id: Some(library_id),
        server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
        library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
    };
    let taken = Backups::new(Some(place))
        .take(&dir, AT, BackupReason::OnDemand, about)
        .unwrap();
    let manifest_path = taken.path.join("backup.json");
    let mut val: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
    val["version"] = serde_json::json!(999);
    std::fs::write(&manifest_path, serde_json::to_vec_pretty(&val).unwrap()).unwrap();

    let target = scratch.path().join("bad-manifest-ver");
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let res = restore(&taken.path, Some(&target), &|_| None, &mut out, &mut err);
    assert!(
        matches!(res, Err(crate::Error::Restore(ref m)) if m.contains("version")),
        "{res:?}"
    );
}

#[cfg(unix)]
#[test]
fn symlinked_backup_root_restores() {
    use std::os::unix::fs::symlink;

    let scratch = Scratch::new();
    let dir = data(&scratch);
    let (server_id, library_id) = with_library(&dir);
    let real_place = scratch.path().join("real-backups");
    std::fs::create_dir(&real_place).unwrap();
    let about = About {
        server_id: Some(server_id),
        library_id: Some(library_id),
        server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
        library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
    };
    let taken = Backups::new(Some(real_place))
        .take(&dir, AT, BackupReason::OnDemand, about)
        .unwrap();

    let backup_link = scratch.path().join("backup-root-symlink");
    symlink(&taken.path, &backup_link).unwrap();
    let restored = scratch.path().join("restored-from-link");
    let (mut out, mut err) = (Vec::new(), Vec::new());
    restore(&backup_link, Some(&restored), &|_| None, &mut out, &mut err).unwrap();
    assert!(restored.join("server.db").exists());
}

#[cfg(unix)]
#[test]
fn symlinked_backups_dir_prunes() {
    use std::os::unix::fs::symlink;

    let scratch = Scratch::new();
    let dir = data(&scratch);
    let (server_id, library_id) = with_library(&dir);
    let real_place = scratch.path().join("real-backups");
    std::fs::create_dir(&real_place).unwrap();
    let link_place = scratch.path().join("link-backups");
    symlink(&real_place, &link_place).unwrap();
    let about = About {
        server_id: Some(server_id),
        library_id: Some(library_id),
        server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
        library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
    };
    for i in 0..=31i64 {
        Backups::new(Some(link_place.clone()))
            .take(&dir, AT + i * 1_000, BackupReason::OnDemand, about)
            .unwrap();
    }
    let kept = std::fs::read_dir(&real_place)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("ritornel-backup-"))
        })
        .count();
    assert_eq!(kept, 30);
}

#[cfg(unix)]
#[test]
fn restore_rejects_child_symlink() {
    use std::os::unix::fs::symlink;

    let scratch = Scratch::new();
    let dir = data(&scratch);
    let (server_id, library_id) = with_library(&dir);
    let place = elsewhere(&scratch);
    let about = About {
        server_id: Some(server_id),
        library_id: Some(library_id),
        server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
        library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
    };
    let taken = Backups::new(Some(place))
        .take(&dir, AT, BackupReason::OnDemand, about)
        .unwrap();

    let outside = scratch.path().join("outside.txt");
    std::fs::write(&outside, b"outside").unwrap();
    let copy_sym = scratch.path().join("child-symlink");
    copy_all(&taken.path, &copy_sym);
    std::fs::remove_file(copy_sym.join("README.txt")).unwrap();
    symlink(&outside, copy_sym.join("README.txt")).unwrap();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    assert!(
        restore(
            &copy_sym,
            Some(&scratch.path().join("t-sym")),
            &|_| None,
            &mut out,
            &mut err
        )
        .is_err()
    );
    assert_eq!(std::fs::read(&outside).unwrap(), b"outside");
}

#[cfg(unix)]
#[test]
fn restore_rejects_fifo_without_blocking() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let (server_id, library_id) = with_library(&dir);
    let place = elsewhere(&scratch);
    let about = About {
        server_id: Some(server_id),
        library_id: Some(library_id),
        server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
        library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
    };
    let taken = Backups::new(Some(place))
        .take(&dir, AT, BackupReason::OnDemand, about)
        .unwrap();

    let copy_fifo = scratch.path().join("child-fifo");
    copy_all(&taken.path, &copy_fifo);
    std::fs::remove_file(copy_fifo.join("backup.json")).unwrap();
    let status = std::process::Command::new("mkfifo")
        .arg(copy_fifo.join("backup.json"))
        .status()
        .unwrap();
    assert!(status.success());
    let (mut out, mut err) = (Vec::new(), Vec::new());
    assert!(
        restore(
            &copy_fifo,
            Some(&scratch.path().join("t-fifo")),
            &|_| None,
            &mut out,
            &mut err
        )
        .is_err()
    );
}

#[test]
fn restore_rejects_tampered_server_migration_ledger() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let (server_id, library_id) = with_library(&dir);
    let place = elsewhere(&scratch);
    let about = About {
        server_id: Some(server_id),
        library_id: Some(library_id),
        server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
        library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
    };
    let taken = Backups::new(Some(place))
        .take(&dir, AT, BackupReason::OnDemand, about)
        .unwrap();
    let (mut out, mut err) = (Vec::new(), Vec::new());

    let tamper_srv = scratch.path().join("tamper-srv");
    copy_all(&taken.path, &tamper_srv);
    {
        let srv = rusqlite::Connection::open(tamper_srv.join("server.db")).unwrap();
        srv.execute_batch(
            "DROP TRIGGER schema_migration_no_update;
             UPDATE schema_migration SET checksum = zeroblob(32) WHERE version = 1;",
        )
        .unwrap();
    }
    let mut m = manifest_of(&tamper_srv);
    m["digests"]["server.db"] =
        json!(ritornel_engine::backup::sha256_file(&tamper_srv.join("server.db")).unwrap());
    std::fs::write(
        tamper_srv.join("backup.json"),
        serde_json::to_vec(&m).unwrap(),
    )
    .unwrap();
    assert!(
        restore(
            &tamper_srv,
            Some(&scratch.path().join("t-srv")),
            &|_| None,
            &mut out,
            &mut err
        )
        .is_err()
    );
}

#[test]
fn restore_rejects_unsettled_catalog_revisions() {
    let scratch = Scratch::new();
    let dir = data(&scratch);
    let (server_id, library_id) = with_library(&dir);
    let place = elsewhere(&scratch);
    let about = About {
        server_id: Some(server_id),
        library_id: Some(library_id),
        server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
        library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
    };
    let taken = Backups::new(Some(place))
        .take(&dir, AT, BackupReason::OnDemand, about)
        .unwrap();
    let (mut out, mut err) = (Vec::new(), Vec::new());

    for (proj, cat) in [(7i64, 8i64), (8i64, 7i64)] {
        let unsettled = scratch.path().join(format!("unsettled-{proj}-{cat}"));
        copy_all(&taken.path, &unsettled);
        {
            let lib = rusqlite::Connection::open(unsettled.join("library.db")).unwrap();
            lib.execute(
                "UPDATE library_meta SET projected_catalog_revision = ?1, catalog_revision = ?2
                 WHERE id = 1",
                [proj, cat],
            )
            .unwrap();
        }
        let mut mu = manifest_of(&unsettled);
        mu["digests"]["library.db"] =
            json!(ritornel_engine::backup::sha256_file(&unsettled.join("library.db")).unwrap());
        std::fs::write(
            unsettled.join("backup.json"),
            serde_json::to_vec(&mu).unwrap(),
        )
        .unwrap();
        assert!(
            restore(
                &unsettled,
                Some(&scratch.path().join(format!("t-u-{proj}-{cat}"))),
                &|_| None,
                &mut out,
                &mut err
            )
            .is_err()
        );
    }
}
