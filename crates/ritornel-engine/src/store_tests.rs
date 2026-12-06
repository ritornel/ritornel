//! Cross-subsystem store tests that exercise `ritornel-store` migrations
//! alongside `ritornel-history` query plans.

use rusqlite::Connection;

use crate::migrate;
use crate::testing::FixedClock;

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
        ritornel_history::test_helpers::LOVED_NOW,
    ] {
        let plan = plan(&connection, sql);
        assert!(
            plan.iter().all(|step| !step.starts_with("SCAN")),
            "{sql}: {plan:?}"
        );
    }
}
