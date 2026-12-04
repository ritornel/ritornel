//! Cross-subsystem store tests that exercise `ritornel-store` migrations and
//! receipt retention alongside `ritornel-engine`'s import and playback modules.

use std::path::Path;
use std::sync::Arc;

use rusqlite::Connection;

use crate::jobs::RECEIPT_LIFE_MS;
use crate::migrate;
use crate::testing::{CountingEntropy, FixedClock};
use crate::{Command, Error, Fingerprint, Id, OsEntropy, ServerStore, SystemClock};

const T0: i64 = 1_763_000_000_000;

fn id(byte: u8) -> Id {
    Id::from_bytes([byte; 16])
}

fn command(byte: u8, tag: &str) -> Command {
    Command {
        id: id(byte),
        fingerprint: Fingerprint::of(tag, tag.as_bytes()),
    }
}

fn store(clock: &Arc<FixedClock>) -> ServerStore {
    ServerStore::open_in_memory(clock.clone(), Arc::new(CountingEntropy::default())).unwrap()
}

fn on_disk(path: &Path) -> Result<ServerStore, Error> {
    ServerStore::open(path, Arc::new(SystemClock), Arc::new(OsEntropy))
}

/// The steps of the plan SQLite makes for `sql`.
fn plan(connection: &Connection, sql: &str) -> Vec<String> {
    connection
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap()
        .query_map([1], |row| row.get(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn a_files_claims_and_an_accounts_loves_are_found_without_reading_every_row() {
    let mut connection = Connection::open_in_memory().unwrap();
    migrate::run(&mut connection, migrate::LIBRARY, &FixedClock::at(0)).unwrap();
    // A rescan clears each changed file's claims before it writes them
    // again, and an import of loves reads the newest of each.
    for sql in [
        "DELETE FROM metadata_claim WHERE source_item_id = ?1",
        "DELETE FROM identifier_claim WHERE source_item_id = ?1",
        crate::import_store::LOVED_NOW,
    ] {
        let plan = plan(&connection, sql);
        assert!(
            plan.iter().all(|step| !step.starts_with("SCAN")),
            "{sql}: {plan:?}"
        );
    }
}

#[test]
fn handoff_recovery_keeps_its_evidence_past_the_retry_window() {
    let clock = Arc::new(FixedClock::at(T0));
    let store = store(&clock);
    let movement = ritornel_contract::PlaybackMoveParams {
        idempotency_key: id(1),
        from: id(20),
        to: id(21),
        entry_id: id(22),
    };
    let pending = crate::playback::PendingMove {
        movement,
        attempt: id(10),
        created_at_ms: 0,
    };
    store.begin_move(command(1, "move")).unwrap();
    store.expect_load(pending).unwrap();
    for (byte, method) in [
        (2, "link.handoff.load"),
        (3, "link.handoff.load"),
        (4, "link.handoff.take"),
        (6, "link.renew"),
    ] {
        store
            .record_command(
                id(0x0d),
                command(byte, method),
                method,
                "null".to_owned(),
                None,
            )
            .unwrap();
    }
    // Another player's load, later, is not this one's latest, nor does
    // what that player does end this one's take.
    store
        .record_command(
            id(0x0e),
            command(7, "link.handoff.load"),
            "link.handoff.load",
            "null".to_owned(),
            None,
        )
        .unwrap();
    clock.set(T0 + RECEIPT_LIFE_MS + 1);
    let kept = |byte, method| {
        store
            .stored_result(command(byte, method))
            .unwrap()
            .is_some()
    };
    store.prune_receipts().unwrap();
    assert!(kept(1, "move"));
    assert!(!kept(2, "link.handoff.load"));
    assert!(kept(3, "link.handoff.load"));
    assert!(kept(4, "link.handoff.take"));
    assert!(kept(7, "link.handoff.load"));

    store.forget_move(pending).unwrap();
    store
        .record_command(
            id(0x0d),
            command(5, "queue.clear"),
            "queue.clear",
            "null".to_owned(),
            None,
        )
        .unwrap();
    store.prune_receipts().unwrap();
    assert!(!kept(1, "move"));
    assert!(!kept(4, "link.handoff.take"));
    assert!(kept(6, "link.renew"));
}

#[test]
fn migrating_schema_four_gives_everything_played_to_the_servers_own_player() {
    use crate::playback::Repeat;
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("server.db");
    let mut db = Connection::open(&path).unwrap();
    migrate::run(&mut db, &migrate::SERVER[..4], &FixedClock::at(T0)).unwrap();
    db.execute_batch(include_str!("../saved/server/0004.sql"))
        .unwrap();
    // Each row as it was, with its column names, but for what is new.
    let rows = |db: &Connection, table: &str| -> Vec<std::collections::BTreeMap<String, String>> {
        let columns: Vec<String> = db
            .prepare("SELECT name FROM pragma_table_info(?1)")
            .unwrap()
            .query_map([table], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let quoted: Vec<String> = columns
            .iter()
            .map(|name| format!("quote({name})"))
            .collect();
        db.prepare(&format!(
            "SELECT {} FROM {table} ORDER BY id",
            quoted.join(", ")
        ))
        .unwrap()
        .query_map([], |row| {
            columns
                .iter()
                .enumerate()
                .map(|(at, name)| Ok((name.clone(), row.get(at)?)))
                .collect()
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    };
    let tables = [
        "queue_entry",
        "playback_session",
        "listen_staging",
        "outbox",
    ];
    let before = tables.map(|table| rows(&db, table));
    drop(db);

    let store = on_disk(&path).unwrap();
    assert_eq!(store.migrations_applied(), migrate::SERVER.len() - 4);
    let db = Connection::open(&path).unwrap();
    for (table, before) in tables.iter().zip(before) {
        assert!(!before.is_empty(), "{table}");
        let mut after = rows(&db, table);
        for row in &mut after {
            if *table != "outbox" {
                assert_eq!(
                    row.remove("player_pid").as_deref(),
                    Some("X'01020304050607080910111213141516'"),
                    "{table}"
                );
            }
            if *table == "listen_staging" {
                assert_eq!(row.remove("device_kind").as_deref(), Some("NULL"));
                assert_eq!(row.remove("via").as_deref(), Some("NULL"));
            }
        }
        assert_eq!(after, before, "{table}");
    }
    let left: i64 = db
        .query_row(
            "SELECT (SELECT count(*) FROM sqlite_schema WHERE name GLOB '*_before')
                  + (SELECT count(*) FROM pragma_foreign_key_check)",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(left, 0);
    // The move under way is the server's own player's, as is the last
    // one loaded.
    let settings: Vec<(String, String)> = db
        .prepare(
            "SELECT key, value_json FROM server_setting WHERE key GLOB 'handoff.*' ORDER BY key",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let own = "01020304-0506-0708-0910-111213141516";
    assert_eq!(
        settings,
        [
            (
                format!("handoff.load.{own}"),
                "\"78787878-7878-7878-7878-787878787878\"".to_owned()
            ),
            (
                format!("handoff.take.{own}.79797979-7979-7979-7979-797979797979"),
                "{\"taken\":true}".to_owned()
            ),
        ]
    );

    // And the player finds all of it.
    let player = store.identity().unwrap().unwrap().server_id;
    assert_eq!(player.to_string(), own);
    let entries = store.queue(player).unwrap();
    assert_eq!(
        entries.iter().map(|entry| entry.row).collect::<Vec<_>>(),
        [4, 9]
    );
    assert_eq!(entries[1].failed_reason.as_deref(), Some("missing"));
    let session = store.playback_session(player).unwrap();
    assert_eq!(
        (session.current, session.position_ms, session.queue_revision),
        (Some(4), 65_000, 12)
    );
    assert_eq!(
        (
            session.volume,
            session.muted,
            session.shuffle,
            session.repeat
        ),
        (0.25, true, true, Repeat::All)
    );
    assert_eq!(store.reserve_entry_rows(3).unwrap(), 10);
    assert_eq!(store.reserve_entry_rows(1).unwrap(), 13);
    // The listen a crash left open is closed as its own, and resumed.
    let open = Id::from_bytes([0xd2; 16]);
    assert_eq!(store.close_crashed_listens().unwrap(), [open]);
    let closed = store.staged_listen(open).unwrap().unwrap();
    assert_eq!(closed.started.player, player);
    assert_eq!(closed.ended.unwrap().end_position_ms, 60_000);
    let session = store.playback_session(player).unwrap();
    assert_eq!(
        (session.resume_listen, session.position_ms),
        (Some(open), 60_000)
    );
    assert_eq!(store.undelivered_listens().unwrap(), 2);
}

/// A server records its identity before it has a player, so a queue or a
/// session with no identity is a file made by hand. Nothing in it is
/// given away or dropped; without them, it is taken forward.
#[test]
fn migrating_schema_four_with_no_identity_stops_at_a_queue_or_a_session_and_keeps_both() {
    let refused = [
        "DELETE FROM server_identity",
        "DELETE FROM server_identity; DELETE FROM playback_session",
        "DELETE FROM server_identity; DELETE FROM playback_session;
         DELETE FROM queue_entry;
         INSERT INTO playback_session (id, updated_at_ms) VALUES (1, 0)",
    ];
    let at_four = |path: &Path, change: &str| {
        let mut db = Connection::open(path).unwrap();
        migrate::run(&mut db, &migrate::SERVER[..4], &FixedClock::at(T0)).unwrap();
        db.execute_batch(include_str!("../saved/server/0004.sql"))
            .unwrap();
        db.execute_batch(change).unwrap();
    };
    let held = |path: &Path| -> (i64, i64, i64, i64) {
        Connection::open(path)
            .unwrap()
            .query_row(
                "SELECT (SELECT max(version) FROM schema_migration),
                        (SELECT count(*) FROM queue_entry),
                        (SELECT count(*) FROM playback_session),
                        (SELECT count(*) FROM listen_staging)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap()
    };
    for change in refused {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("server.db");
        at_four(&path, change);
        let before = held(&path);
        assert_eq!(before.0, 4);
        let opened = on_disk(&path);
        assert!(
            matches!(opened, Err(Error::MigrationFailed { version: 5, .. })),
            "{change}: {opened:?}"
        );
        assert_eq!(held(&path), before, "{change}");
    }

    // With neither, there is nothing to give: the listens staged say
    // whose they are.
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("server.db");
    at_four(
        &path,
        "DELETE FROM server_identity; DELETE FROM playback_session; DELETE FROM queue_entry",
    );
    let store = on_disk(&path).unwrap();
    assert_eq!(store.schema_version(), crate::SERVER_SCHEMA_VERSION);
    let own = "01020304-0506-0708-0910-111213141516".parse().unwrap();
    for listen in [0xd1, 0xd2] {
        let staged = store
            .staged_listen(Id::from_bytes([listen; 16]))
            .unwrap()
            .unwrap();
        assert_eq!(staged.started.player, own);
    }

    // As is a database with nothing in it.
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("server.db");
    let mut db = Connection::open(&path).unwrap();
    migrate::run(&mut db, &migrate::SERVER[..4], &FixedClock::at(T0)).unwrap();
    drop(db);
    assert_eq!(
        on_disk(&path).unwrap().schema_version(),
        crate::SERVER_SCHEMA_VERSION
    );
}
