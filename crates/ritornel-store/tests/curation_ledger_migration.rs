//! The migration that makes `curation_decision` again keeps every answer a
//! listener ever gave, and all that guards them.

// Rows are read whole here, whatever their columns are.
#![allow(
    clippy::disallowed_methods,
    clippy::indexing_slicing,
    clippy::unwrap_used
)]

use ritornel_store::SystemClock;
use ritornel_store::migrate::{self, LIBRARY, Migrated, Migration};
use ritornel_store::rusqlite::{self, Connection, types::Value};

/// Every kind there was before but `withdraw`, which each has one of.
const KINDS: [&str; 11] = [
    "confirm",
    "decline",
    "stop_asking",
    "keep_apart",
    "metadata_edit",
    "exclude",
    "alias",
    "entity_merge",
    "release_group_choice",
    "group_presentation",
    "group_preferred_release",
];

fn library(path: &std::path::Path) -> Connection {
    let connection = Connection::open(path).unwrap();
    // As the server opens one.
    connection
        .pragma_update(None, "foreign_keys", true)
        .unwrap();
    connection
        .pragma_update(None, "recursive_triggers", true)
        .unwrap();
    connection
}

/// Each origin that a decision may have, with each kind of actor.
const ORIGINS: [(&str, Option<&str>); 5] = [
    ("actor", Some("person")),
    ("actor", Some("agent")),
    ("actor", Some("server")),
    ("resolver", None),
    ("rule", None),
];

/// A library at the version before, with every kind from every origin, of
/// which one is withdrawn. IDs have gaps, and the last is far from the count
/// of rows.
fn before(path: &std::path::Path) -> Connection {
    let mut connection = library(path);
    migrate::run(&mut connection, &LIBRARY[..2], &SystemClock).unwrap();
    let mut insert = connection
        .prepare(
            "INSERT INTO curation_decision
               (id, public_uuid, kind, decision_origin, actor_kind, actor_session_uuid, record,
                withdraws_id, decided_at_ms, rev)
             VALUES (?1, randomblob(16), ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )
        .unwrap();
    for (at, kind) in (1_i64..).zip(KINDS) {
        // The spaces, the escapes and the order of the keys are the record's.
        let record = format!("{{ \"b\":\"T\\u00efn {kind}\",\n  \"a\": [1.50, null, \"é\"] }}");
        for (nth, (origin, actor)) in (0..).zip(ORIGINS) {
            // One of those of a person has no session, as from a terminal.
            let session = actor.map(|_| [u8::try_from(at).unwrap(); 16]);
            let session = session.filter(|_| nth > 0 || at % 2 == 0);
            let id = at * 10 + nth;
            let of_row = (
                id,
                kind,
                origin,
                actor,
                session,
                &record,
                None::<i64>,
                id * 7,
                at,
            );
            insert.execute(of_row).unwrap();
        }
        let undone = (
            1_000 + at,
            "withdraw",
            "actor",
            "agent",
            None::<[u8; 16]>,
            "{}",
            at * 10,
        );
        let (id, kind, origin, actor, session, record, of) = undone;
        insert
            .execute((id, kind, origin, actor, session, record, of, 1, 2))
            .unwrap();
    }
    drop(insert);
    connection
}

/// Each row whole: the type of each value and its bytes.
fn rows(connection: &Connection) -> Vec<Vec<Value>> {
    let mut all = connection
        .prepare("SELECT * FROM curation_decision ORDER BY id")
        .unwrap();
    let columns = all.column_count();
    let all = all.query_map([], |row| (0..columns).map(|at| row.get(at)).collect());
    all.unwrap().collect::<Result<_, _>>().unwrap()
}

fn columns(connection: &Connection) -> Vec<String> {
    let all = connection
        .prepare("SELECT * FROM curation_decision")
        .unwrap();
    all.column_names().map(str::to_owned).collect()
}

/// What stands beside the table, as it was written.
fn guards(connection: &Connection) -> Vec<(String, String, String)> {
    let mut all = connection
        .prepare(
            "SELECT type, name, sql FROM sqlite_schema
             WHERE tbl_name = 'curation_decision' AND type <> 'table' AND sql IS NOT NULL
             ORDER BY type, name",
        )
        .unwrap();
    let all = all.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)));
    all.unwrap().collect::<Result<_, _>>().unwrap()
}

/// The checks and columns of the table, without the one on `kind`.
fn table(connection: &Connection) -> String {
    let sql: String = connection
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name = 'curation_decision'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let (_, body) = sql.split_once('(').unwrap();
    let (first, rest) = body.split_once("CHECK (").unwrap();
    let (second, rest) = rest
        .split_once("kind                TEXT NOT NULL CHECK (")
        .unwrap();
    let after = rest.split_once("decision_origin  ").unwrap().1;
    [first, second, after].concat()
}

/// Adds a decision of this kind, and gives back its row.
fn insert_new(connection: &Connection, kind: &str) -> Result<i64, rusqlite::Error> {
    connection.query_row(
        "INSERT INTO curation_decision
           (public_uuid, kind, decision_origin, record, decided_at_ms, rev)
         VALUES (randomblob(16), ?1, 'rule', '{}', 1, 1) RETURNING id",
        [kind],
        |row| row.get(0),
    )
}

/// A library whose listener never answered anything.
#[test]
fn empty_ledger_starts_counting_from_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut connection = library(&dir.path().join("library.db"));
    migrate::run(&mut connection, &LIBRARY[..2], &SystemClock).unwrap();
    assert_eq!(migrated(&mut connection).applied, 1);
    assert_eq!(rows(&connection), Vec::<Vec<Value>>::new());
    assert_eq!(insert_new(&connection, "match_refusal").unwrap(), 1);
}

fn migrated(connection: &mut Connection) -> Migrated {
    migrate::run(connection, LIBRARY, &SystemClock).unwrap()
}

#[test]
fn ledger_is_kept_row_for_row() {
    let dir = tempfile::tempdir().unwrap();
    let mut connection = before(&dir.path().join("library.db"));
    let (had, of, by, body) = (
        rows(&connection),
        columns(&connection),
        guards(&connection),
        table(&connection),
    );
    assert_eq!((had.len(), by.len()), (66, 6));
    let done = migrated(&mut connection);
    assert_eq!((done.applied, done.version), (1, 3));
    assert_eq!(rows(&connection), had);
    assert_eq!(columns(&connection), of);
    assert_eq!(guards(&connection), by);
    assert_eq!(table(&connection), body);

    // The next IDs are those they would have been, for either new kind.
    for (kind, id) in [("match_choice", 1_012), ("match_refusal", 1_013)] {
        assert_eq!(insert_new(&connection, kind).unwrap(), id);
    }

    let dangling = connection
        .prepare("PRAGMA foreign_key_check")
        .unwrap()
        .exists([])
        .unwrap();
    assert!(!dangling);
    let fine: String = connection
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(fine, "ok");
}

#[test]
fn second_run_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut connection = before(&dir.path().join("library.db"));
    migrated(&mut connection);
    let version = |connection: &Connection| -> i64 {
        connection
            .query_row("PRAGMA schema_version", [], |row| row.get(0))
            .unwrap()
    };
    let had = (rows(&connection), version(&connection));
    let again = migrated(&mut connection);
    assert_eq!((again.applied, again.version), (0, 3));
    assert_eq!((rows(&connection), version(&connection)), had);
}

/// Whichever statement fails, the last of them included.
#[test]
fn failure_leaves_the_old_table() {
    let dir = tempfile::tempdir().unwrap();
    let mut connection = before(&dir.path().join("library.db"));
    let had = (rows(&connection), guards(&connection), table(&connection));
    let last = LIBRARY.last().unwrap();
    let broken: &'static str = format!("{}\nSELECT no_such_function();", last.sql).leak();
    let broken = Migration {
        sql: broken,
        ..*last
    };
    let all = [&LIBRARY[..2], &[broken]].concat();
    migrate::run(&mut connection, &all, &SystemClock).unwrap_err();
    assert_eq!(
        (rows(&connection), guards(&connection), table(&connection)),
        had
    );
    // What was meant to be made is not there, and the kinds are closed still.
    insert_new(&connection, "match_choice").unwrap_err();
    assert_eq!(migrated(&mut connection).applied, 1);
    assert_eq!(rows(&connection), had.0);
}

#[test]
fn triggers_and_checks_hold_after_the_migration() {
    let dir = tempfile::tempdir().unwrap();
    let mut connection = before(&dir.path().join("library.db"));
    // Answer 10 is withdrawn by 1001, and answer 13 stands.
    let again = |id: &str, public: &str| {
        format!(
            "INSERT OR REPLACE INTO curation_decision
             SELECT {id}, {public}, kind, decision_origin, actor_kind, actor_session_uuid, record,
                    withdraws_id, decided_at_ms, rev
             FROM curation_decision WHERE id = 13"
        )
    };
    let change = "UPDATE curation_decision SET record = '{}' WHERE id = 13";
    let mut refused = vec![
        ("changed", change.to_owned(), "immutable"),
        (
            "deleted",
            "DELETE FROM curation_decision WHERE id = 13".to_owned(),
            "immutable",
        ),
        ("ID used again", again("13", "randomblob(16)"), "immutable"),
        (
            "public ID used again",
            again("NULL", "public_uuid"),
            "immutable",
        ),
    ];
    // The public ID's length, the kind, the origin, the actor, their session,
    // the record and the row that is withdrawn.
    let insert = |row: &str| {
        let (length, row) = row.split_once(',').unwrap();
        format!(
            "INSERT INTO curation_decision
               (public_uuid, kind, decision_origin, actor_kind, actor_session_uuid, record,
                withdraws_id, decided_at_ms, rev)
             VALUES (randomblob({length}), {row}, 1, 1)"
        )
    };
    for (what, row, why) in [
        (
            "withdrawn twice",
            "16, 'withdraw', 'rule', NULL, NULL, '{}', 10",
            "immutable",
        ),
        (
            "withdrawal withdrawn",
            "16, 'withdraw', 'rule', NULL, NULL, '{}', 1001",
            "must target a non-withdraw",
        ),
        (
            "nothing withdrawn",
            "16, 'withdraw', 'rule', NULL, NULL, '{}', 777",
            "must target a non-withdraw",
        ),
        (
            "withdrawal of nothing named",
            "16, 'withdraw', 'rule', NULL, NULL, '{}', NULL",
            "CHECK",
        ),
        (
            "other kind that withdraws",
            "16, 'exclude', 'rule', NULL, NULL, '{}', 13",
            "CHECK",
        ),
        (
            "no JSON",
            "16, 'exclude', 'rule', NULL, NULL, '{', NULL",
            "CHECK",
        ),
        (
            "actor of no kind",
            "16, 'exclude', 'actor', NULL, NULL, '{}', NULL",
            "CHECK",
        ),
        (
            "rule with an actor",
            "16, 'exclude', 'rule', 'person', NULL, '{}', NULL",
            "CHECK",
        ),
        (
            "rule in a session",
            "16, 'exclude', 'rule', NULL, randomblob(16), '{}', NULL",
            "CHECK",
        ),
        (
            "short session",
            "16, 'exclude', 'actor', 'person', randomblob(4), '{}', NULL",
            "CHECK",
        ),
        (
            "short public ID",
            "4, 'exclude', 'rule', NULL, NULL, '{}', NULL",
            "CHECK",
        ),
        (
            "other origin",
            "16, 'exclude', 'whim', NULL, NULL, '{}', NULL",
            "CHECK",
        ),
        ("no kind", "16, '', 'rule', NULL, NULL, '{}', NULL", "CHECK"),
    ] {
        refused.push((what, insert(row), why));
    }
    let try_all = |connection: &mut Connection| {
        for (what, sql, why) in &refused {
            let transaction = connection.transaction().unwrap();
            let error = transaction.execute(sql, []).unwrap_err().to_string();
            assert!(error.contains(why), "{what}: {error}");
        }
    };
    try_all(&mut connection);
    migrated(&mut connection);
    try_all(&mut connection);
    // A standing answer can be withdrawn, once.
    let withdraw = insert("16, 'withdraw', 'rule', NULL, NULL, '{}', 13");
    connection.execute(&withdraw, []).unwrap();
    let twice: rusqlite::Error = connection.execute(&withdraw, []).unwrap_err();
    assert!(twice.to_string().contains("immutable"));
}
