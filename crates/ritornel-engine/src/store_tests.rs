//! Cross-subsystem store tests that exercise `ritornel-store` migrations and
//! receipt retention alongside `ritornel-engine`'s import and playback modules.

use std::sync::Arc;

use rusqlite::Connection;

use crate::jobs::RECEIPT_LIFE_MS;
use crate::migrate;
use crate::testing::{CountingEntropy, FixedClock};
use crate::{Command, Fingerprint, Id, ServerStore};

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
    // Reading a revision's cached facts uses its primary key, and an import of
    // loves reads the newest of each.
    for sql in [
        "SELECT claims_json FROM source_item_facts WHERE revision_id = ?1",
        ritornel_history::import_store::LOVED_NOW,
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
        command_id: id(1).into(),
        from: id(20).into(),
        to: id(21).into(),
        entry_id: id(22).into(),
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
fn move_journaled_before_upgrade_is_still_owed() {
    let clock = Arc::new(FixedClock::at(T0));
    let store = store(&clock);
    let legacy = serde_json::json!({
        "movement": {
            "idempotencyKey": id(1).to_string(),
            "from": id(20).to_string(),
            "to": id(21).to_string(),
            "entryId": id(22).to_string(),
        },
        "attempt": id(10).to_string(),
        "createdAtMs": T0,
    });
    store
        .transact(move |tx, _, _| {
            for (key, value) in [
                (format!("move.{}", id(1)), legacy.to_string()),
                (format!("move.{}", id(2)), "{\"movement\":7}".to_owned()),
            ] {
                tx.execute(
                    "INSERT INTO server_setting(key, value_json) VALUES (?1, ?2)",
                    (key, value),
                )?;
            }
            Ok(())
        })
        .unwrap();
    let moves = store.pending_moves().unwrap();
    assert_eq!(moves.len(), 1, "the row that does not read is skipped");
    let pending = moves[0];
    assert_eq!(Id::from(pending.movement.command_id), id(1));
    assert_eq!(Id::from(pending.movement.to), id(21));
    assert_eq!(pending.attempt, id(10));
    store.forget_move(pending).unwrap();
    assert!(store.pending_moves().unwrap().is_empty());
}
