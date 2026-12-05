//! The migration runner: numbered SQL files that are only ever added to,
//! applied in order on the writer. See "Migrations" in
//! docs/internals/server.md.
//!
//! The ledger is the table `schema_migration`, which the first migration of
//! each database creates. A database's schema version is the highest number
//! in it.

use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use sha2::{Digest, Sha256};

use crate::sql_row;
use crate::sql_row::SelectSpec;
use crate::{Clock, Error};

/// One migration, as shipped.
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    /// Its number. A database's migrations are numbered from 1 with no gaps.
    pub version: i64,
    /// The file's name without `.sql`.
    pub name: &'static str,
    /// The file. It is never edited once it has shipped.
    pub sql: &'static str,
}

impl Migration {
    /// What the ledger keeps to notice a changed file: the SHA-256 of its
    /// bytes.
    fn checksum(&self) -> [u8; 32] {
        Sha256::digest(self.sql.as_bytes()).into()
    }
}

/// The migrations of `server.db`.
pub const SERVER: &[Migration] = &[Migration {
    version: 1,
    name: "0001_initial",
    sql: include_str!("../migrations/server/0001_initial.sql"),
}];

/// The migrations of `library.db`.
pub const LIBRARY: &[Migration] = &[
    Migration {
        version: 1,
        name: "0001_library",
        sql: include_str!("../../ritornel-engine/migrations/library/0001_library.sql"),
    },
    Migration {
        version: 2,
        name: "0002_fold_search_text",
        sql: include_str!("../../ritornel-engine/migrations/library/0002_fold_search_text.sql"),
    },
    Migration {
        version: 3,
        name: "0003_claim_and_love_indexes",
        sql: include_str!(
            "../../ritornel-engine/migrations/library/0003_claim_and_love_indexes.sql"
        ),
    },
    Migration {
        version: 4,
        name: "0004_observation_recording_correction",
        sql: include_str!(
            "../../ritornel-engine/migrations/library/0004_observation_recording_correction.sql"
        ),
    },
    Migration {
        version: 5,
        name: "0005_artist_keys",
        sql: include_str!("../../ritornel-engine/migrations/library/0005_artist_keys.sql"),
    },
    Migration {
        version: 6,
        name: "0006_alias_spellings_and_unbind",
        sql: include_str!(
            "../../ritornel-engine/migrations/library/0006_alias_spellings_and_unbind.sql"
        ),
    },
    Migration {
        version: 7,
        name: "0007_delivery_sender",
        sql: include_str!("../../ritornel-engine/migrations/library/0007_delivery_sender.sql"),
    },
    Migration {
        version: 8,
        name: "0008_spotify_streams",
        sql: include_str!("../../ritornel-engine/migrations/library/0008_spotify_streams.sql"),
    },
    Migration {
        version: 9,
        name: "0009_corrections",
        sql: include_str!("../../ritornel-engine/migrations/library/0009_corrections.sql"),
    },
    Migration {
        version: 10,
        name: "0010_actor_attribution",
        sql: include_str!("../../ritornel-engine/migrations/library/0010_actor_attribution.sql"),
    },
    Migration {
        version: 11,
        name: "0011_external_players",
        sql: include_str!("../../ritornel-engine/migrations/library/0011_external_players.sql"),
    },
    Migration {
        version: 12,
        name: "0012_portable_sync",
        sql: include_str!("../../ritornel-engine/migrations/library/0012_portable_sync.sql"),
    },
    Migration {
        version: 13,
        name: "0013_mtp_zune_sync",
        sql: include_str!("../../ritornel-engine/migrations/library/0013_mtp_zune_sync.sql"),
    },
    Migration {
        version: 14,
        name: "0014_device_skip_choice",
        sql: include_str!("../../ritornel-engine/migrations/library/0014_device_skip_choice.sql"),
    },
    Migration {
        version: 15,
        name: "0015_member_anchored_identity_and_curation_decision",
        sql: include_str!(
            "../../ritornel-engine/migrations/library/0015_member_anchored_identity_and_curation_decision.sql"
        ),
    },
    Migration {
        version: 16,
        name: "0016_resolver_task_and_catalog_revisions",
        sql: include_str!(
            "../../ritornel-engine/migrations/library/0016_resolver_task_and_catalog_revisions.sql"
        ),
    },
];

/// What a run did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Migrated {
    /// How many migrations this run applied. 0 when the database was up to
    /// date.
    pub applied: usize,
    /// The schema version the database is at now.
    pub version: i64,
}

sql_row! {
    struct ForeignKeyViolationRow {
        table: String,
        _rowid: Option<i64>,
        _parent: String,
        _fkid: i64,
    }
}

sql_row! {
    /// One applied migration entry from `schema_migration`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct MigrationRecord {
        /// Applied migration version number.
        pub version: i64,
        /// SHA-256 checksum recorded when the migration ran.
        pub checksum: Vec<u8>,
    }
}

fn pending_slice<'a>(
    connection: &Connection,
    migrations: &'a [Migration],
) -> Result<(i64, usize, &'a [Migration]), Error> {
    let recorded = recorded(connection)?;
    let known = migrations.last().map_or(0, |last| last.version);
    if let Some(newest) = recorded.last()
        && newest.version > known
    {
        return Err(Error::NewerSchema {
            found: newest.version,
            known,
        });
    }

    let mut shipped = migrations.iter();
    for entry in &recorded {
        match shipped.next() {
            Some(migration) if migration.version != entry.version => {
                return Err(Error::MigrationGap {
                    missing: migration.version,
                });
            }
            Some(migration) if migration.checksum().as_slice() != entry.checksum.as_slice() => {
                return Err(Error::ChangedMigration {
                    version: entry.version,
                });
            }
            _ => {}
        }
    }
    Ok((known, recorded.len(), shipped.as_slice()))
}

/// Accepts an empty ledger or a prefix of the shipped migrations with matching checksums.
pub fn check_compatible(connection: &Connection, migrations: &[Migration]) -> Result<(), Error> {
    pending_slice(connection, migrations).map(|_| ())
}

/// Checks that an existing database is already at the newest of `migrations`
/// without applying any migrations or writing to the database.
pub fn verify(connection: &Connection, migrations: &[Migration]) -> Result<Migrated, Error> {
    let (known, recorded_count, remaining) = pending_slice(connection, migrations)?;
    if recorded_count == 0 {
        return Err(Error::Invalid("this database has not been initialized yet"));
    }
    if !remaining.is_empty() {
        return Err(Error::Invalid(
            "this database needs migration; start `ritornel-server serve` once so its \
             pre-migration backup runs first",
        ));
    }
    Ok(Migrated {
        applied: 0,
        version: known,
    })
}

/// Brings a database up to the newest of `migrations`.
///
/// Nothing is changed unless the database is one this program can take
/// forward: empty, or holding a ledger whose every entry is a shipped
/// migration with the checksum it had when it was applied. Each migration
/// then runs in a transaction of its own with its ledger row, so a failure
/// leaves the database at the migration before it.
pub fn run(
    connection: &mut Connection,
    migrations: &[Migration],
    clock: &dyn Clock,
) -> Result<Migrated, Error> {
    let (known, _, remaining) = pending_slice(connection, migrations)?;
    if remaining.is_empty() {
        return Ok(Migrated {
            applied: 0,
            version: known,
        });
    }
    let shipped = remaining.iter();
    // SQL migrations can fold search text exactly as queries do.
    connection.create_scalar_function(
        "search_fold",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            Ok(ctx
                .get::<Option<String>>(0)?
                .as_deref()
                .map(ritornel_domain::normalize::fold))
        },
    )?;

    // A migration that changes a table rebuilds it: a new table, the rows
    // copied, the old one dropped. SQLite's procedure for that turns foreign
    // keys off for the migration, which only works outside a transaction,
    // and checks them before the commit, so a migration can never leave a
    // dangling reference behind. They are on again whatever happens.
    let enforced: bool = connection.query_row("PRAGMA foreign_keys", [], sql_row::scalar)?;
    connection.pragma_update(None, "foreign_keys", false)?;
    let applied = apply(connection, shipped, clock);
    connection.pragma_update(None, "foreign_keys", enforced)?;
    connection.remove_function("search_fold", 1)?;
    Ok(Migrated {
        applied: applied?,
        version: known,
    })
}

/// Applies each of `migrations` in a transaction of its own with its ledger
/// row, and returns how many it applied.
fn apply<'a>(
    connection: &mut Connection,
    migrations: impl Iterator<Item = &'a Migration>,
    clock: &dyn Clock,
) -> Result<usize, Error> {
    let mut applied = 0;
    for migration in migrations {
        let failed = |source| Error::MigrationFailed {
            version: migration.version,
            source,
        };
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failed)?;
        transaction.execute_batch(migration.sql).map_err(failed)?;
        let dangling = transaction
            .query_row(
                "PRAGMA foreign_key_check",
                [],
                ForeignKeyViolationRow::decode,
            )
            .optional()
            .map_err(failed)?;
        if let Some(violation) = dangling {
            return Err(failed(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY),
                Some(format!(
                    "the migration leaves a dangling reference in {}",
                    violation.table
                )),
            )));
        }
        transaction
            .execute(
                "INSERT INTO schema_migration (version, name, checksum, applied_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                (
                    migration.version,
                    migration.name,
                    migration.checksum(),
                    clock.now_ms(),
                ),
            )
            .map_err(failed)?;
        transaction.commit().map_err(failed)?;
        applied += 1;
    }
    Ok(applied)
}

/// The ledger, oldest first: each applied migration's number and checksum.
/// An empty database has none. A database with tables and no ledger is not
/// ours.
pub fn recorded(connection: &Connection) -> Result<Vec<MigrationRecord>, Error> {
    let ledger: Option<String> = connection
        .query_row(
            "SELECT name FROM sqlite_schema WHERE type = 'table' AND name = 'schema_migration'",
            [],
            sql_row::scalar,
        )
        .optional()?;
    if ledger.is_none() {
        let objects: i64 =
            connection.query_row("SELECT count(*) FROM sqlite_schema", [], sql_row::scalar)?;
        return if objects == 0 {
            Ok(Vec::new())
        } else {
            Err(Error::ForeignDatabase)
        };
    }
    Ok(MigrationRecord::query_all(
        connection,
        "FROM schema_migration ORDER BY version",
        [],
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::FixedClock;

    const FIRST: Migration = Migration {
        version: 1,
        name: "0001_first",
        sql: "CREATE TABLE schema_migration (
                version INTEGER PRIMARY KEY, name TEXT NOT NULL, checksum BLOB NOT NULL,
                applied_at_ms INTEGER NOT NULL
              ) STRICT;
              CREATE TABLE fixture_album (id INTEGER PRIMARY KEY, title TEXT NOT NULL) STRICT;",
    };
    const SECOND: Migration = Migration {
        version: 2,
        name: "0002_second",
        sql: "ALTER TABLE fixture_album ADD COLUMN year INTEGER;",
    };
    const BROKEN_THIRD: Migration = Migration {
        version: 3,
        name: "0003_broken",
        sql: "CREATE TABLE fixture_track (id INTEGER PRIMARY KEY) STRICT;
              INSERT INTO no_such_table VALUES (1);",
    };

    sql_row! {
        struct LedgerRow {
            version: i64,
            name: String,
            applied_at_ms: i64,
        }
    }

    sql_row! {
        struct SchemaRow {
            name: String,
            sql: Option<String>,
        }
    }

    sql_row! {
        struct ActorRow {
            actor_kind: String,
            actor_session_pid: [u8; 16],
        }
    }

    fn ledger(connection: &Connection) -> Vec<(i64, String, i64)> {
        LedgerRow::query_all(connection, "FROM schema_migration ORDER BY version", [])
            .unwrap()
            .into_iter()
            .map(|r| (r.version, r.name, r.applied_at_ms))
            .collect()
    }

    fn tables(connection: &Connection) -> Vec<String> {
        connection
            .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")
            .unwrap()
            .query_map([], sql_row::scalar)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn a_fresh_database_gets_every_migration_and_a_ledger_row_for_each() {
        let mut connection = Connection::open_in_memory().unwrap();
        let clock = FixedClock::at(1_700_000_000_000);
        let migrated = run(&mut connection, &[FIRST, SECOND], &clock).unwrap();
        assert_eq!(
            migrated,
            Migrated {
                applied: 2,
                version: 2
            }
        );
        assert_eq!(
            ledger(&connection),
            [
                (1, "0001_first".to_owned(), 1_700_000_000_000),
                (2, "0002_second".to_owned(), 1_700_000_000_000),
            ]
        );
        let checksum: Vec<u8> = connection
            .query_row(
                "SELECT checksum FROM schema_migration WHERE version = 2",
                [],
                sql_row::scalar,
            )
            .unwrap();
        assert_eq!(checksum, Sha256::digest(SECOND.sql.as_bytes()).to_vec());
        connection
            .execute(
                "INSERT INTO fixture_album (title, year) VALUES ('An Invented Record', 1999)",
                [],
            )
            .unwrap();
    }

    #[test]
    fn running_again_changes_nothing() {
        let mut connection = Connection::open_in_memory().unwrap();
        let clock = FixedClock::at(1_000);
        run(&mut connection, &[FIRST, SECOND], &clock).unwrap();
        let before = ledger(&connection);

        clock.set(2_000);
        let again = run(&mut connection, &[FIRST, SECOND], &clock).unwrap();
        assert_eq!(
            again,
            Migrated {
                applied: 0,
                version: 2
            }
        );
        assert_eq!(ledger(&connection), before);
    }

    #[test]
    fn a_later_version_of_the_program_applies_only_what_is_new() {
        let mut connection = Connection::open_in_memory().unwrap();
        let clock = FixedClock::at(1_000);
        run(&mut connection, &[FIRST], &clock).unwrap();

        clock.set(2_000);
        let migrated = run(&mut connection, &[FIRST, SECOND], &clock).unwrap();
        assert_eq!(
            migrated,
            Migrated {
                applied: 1,
                version: 2
            }
        );
        assert_eq!(
            ledger(&connection),
            [
                (1, "0001_first".to_owned(), 1_000),
                (2, "0002_second".to_owned(), 2_000),
            ]
        );
    }

    #[test]
    fn a_shipped_migration_that_changed_is_refused() {
        let mut connection = Connection::open_in_memory().unwrap();
        let clock = FixedClock::at(1_000);
        run(&mut connection, &[FIRST, SECOND], &clock).unwrap();

        let edited = Migration {
            sql: "ALTER TABLE fixture_album ADD COLUMN year TEXT;",
            ..SECOND
        };
        let refused = run(&mut connection, &[FIRST, edited], &clock);
        assert!(
            matches!(refused, Err(Error::ChangedMigration { version: 2 })),
            "{refused:?}"
        );
    }

    #[test]
    fn a_changed_migration_is_refused_before_a_new_one_is_applied() {
        let mut connection = Connection::open_in_memory().unwrap();
        let clock = FixedClock::at(1_000);
        run(&mut connection, &[FIRST], &clock).unwrap();

        let edited = Migration {
            sql: "CREATE TABLE schema_migration (version INTEGER PRIMARY KEY);",
            ..FIRST
        };
        let refused = run(&mut connection, &[edited, SECOND], &clock);
        assert!(
            matches!(refused, Err(Error::ChangedMigration { version: 1 })),
            "{refused:?}"
        );
        assert_eq!(ledger(&connection).len(), 1);
    }

    #[test]
    fn a_database_from_a_newer_program_is_refused_and_left_alone() {
        let mut connection = Connection::open_in_memory().unwrap();
        let clock = FixedClock::at(1_000);
        run(&mut connection, &[FIRST, SECOND], &clock).unwrap();

        let refused = run(&mut connection, &[FIRST], &clock);
        assert!(
            matches!(refused, Err(Error::NewerSchema { found: 2, known: 1 })),
            "{refused:?}"
        );
        assert_eq!(ledger(&connection).len(), 2);
    }

    #[test]
    fn a_database_something_else_made_is_refused_and_left_alone() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch("CREATE TABLE somebody_elses (id INTEGER PRIMARY KEY)")
            .unwrap();
        let refused = run(&mut connection, &[FIRST], &FixedClock::at(1_000));
        assert!(
            matches!(refused, Err(Error::ForeignDatabase)),
            "{refused:?}"
        );
        assert_eq!(tables(&connection), ["somebody_elses"]);
    }

    #[test]
    fn a_ledger_with_a_missing_number_is_refused() {
        let mut connection = Connection::open_in_memory().unwrap();
        let clock = FixedClock::at(1_000);
        run(&mut connection, &[FIRST, SECOND], &clock).unwrap();
        connection
            .execute("DELETE FROM schema_migration WHERE version = 1", [])
            .unwrap();
        let refused = run(&mut connection, &[FIRST, SECOND], &clock);
        assert!(
            matches!(refused, Err(Error::MigrationGap { missing: 1 })),
            "{refused:?}"
        );
    }

    #[test]
    fn a_migration_that_fails_leaves_the_database_at_the_one_before() {
        let mut connection = Connection::open_in_memory().unwrap();
        let clock = FixedClock::at(1_000);
        let failed = run(&mut connection, &[FIRST, SECOND, BROKEN_THIRD], &clock);
        assert!(
            matches!(failed, Err(Error::MigrationFailed { version: 3, .. })),
            "{failed:?}"
        );
        assert_eq!(ledger(&connection).len(), 2);
        // The table the broken migration made before it failed is gone too.
        assert_eq!(tables(&connection), ["fixture_album", "schema_migration"]);
    }

    #[test]
    fn the_shipped_migrations_are_numbered_from_1_and_named_by_number() {
        for database in [SERVER, LIBRARY] {
            for (index, migration) in database.iter().enumerate() {
                let number = i64::try_from(index).unwrap() + 1;
                assert_eq!(migration.version, number);
                assert!(
                    migration.name.starts_with(&format!("{number:04}_")),
                    "{}",
                    migration.name
                );
            }
        }
    }

    /// The tables that record who said each of their rows.
    const ATTRIBUTED: [&str; 5] = [
        "metadata_edit",
        "identity_decision",
        "identity_exclusion",
        "listener_rating",
        "answer",
    ];

    /// A library at schema 9, with rows of several kinds in every table that
    /// records who said them.
    fn at_schema_nine(connection: &mut Connection) {
        connection
            .execute_batch("PRAGMA foreign_keys = ON")
            .unwrap();
        crate::testing::library_at_schema_nine(connection);
        for table in ATTRIBUTED {
            let kinds: i64 = connection
                .query_row(
                    &format!("SELECT count(DISTINCT actor_kind) FROM {table}"),
                    [],
                    sql_row::scalar,
                )
                .unwrap();
            assert!(kinds >= 2, "{table} has rows of several kinds");
        }
    }

    /// Every row of every table but the migration ledger, as SQL literals.
    fn rows(connection: &Connection) -> std::collections::BTreeMap<String, Vec<String>> {
        tables(connection)
            .into_iter()
            .filter(|table| table != "schema_migration")
            .map(|table| {
                let columns: Vec<String> = connection
                    .prepare("SELECT 'quote(\"' || name || '\")' FROM pragma_table_info(?1)")
                    .unwrap()
                    .query_map([&table], sql_row::scalar)
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap();
                let rows = connection
                    .prepare(&format!(
                        "SELECT concat_ws(',', {}) FROM \"{table}\" ORDER BY 1",
                        columns.join(", ")
                    ))
                    .unwrap()
                    .query_map([], sql_row::scalar)
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap();
                (table, rows)
            })
            .collect()
    }

    /// Every table, index, trigger and view, by its name, with its SQL.
    fn schema(connection: &Connection) -> std::collections::BTreeMap<String, Option<String>> {
        SchemaRow::query_all(connection, "FROM sqlite_schema", [])
            .unwrap()
            .into_iter()
            .map(|row| (row.name, row.sql))
            .collect()
    }

    #[test]
    fn attributing_servers_keeps_every_row_and_adds_only_who_may_be_named_and_the_zones_revision() {
        let mut connection = Connection::open_in_memory().unwrap();
        at_schema_nine(&mut connection);
        let (mut rows_before, mut expected) = (rows(&connection), schema(&connection));

        let migrated = run(&mut connection, &LIBRARY[..10], &FixedClock::at(2_000)).unwrap();
        assert_eq!((migrated.applied, migrated.version), (1, 10));
        // Each listener's zones are at the newest revision that set one, and
        // at 0 where none did.
        for (listener, zones_rev) in rows_before
            .get_mut("listener")
            .unwrap()
            .iter_mut()
            .zip([4, 0])
        {
            listener.push_str(&format!(",{zones_rev}"));
        }
        assert_eq!(rows(&connection), rows_before);
        let sql = expected.get_mut("listener").unwrap().as_mut().unwrap();
        *sql = sql.replace(") STRICT", ", zones_rev INTEGER NOT NULL DEFAULT 0) STRICT");

        // The same tables, indexes and triggers, but for one more kind in
        // each of the five.
        for table in ATTRIBUTED {
            let sql = expected.get_mut(table).unwrap().as_mut().unwrap();
            *sql = sql
                .replace(
                    &format!("CREATE TABLE \"{table}\""),
                    &format!("CREATE TABLE {table}"),
                )
                .replace("'person', 'agent'", "'person', 'agent', 'server'");
        }
        // But for how it is spaced.
        let squeeze = |schema: std::collections::BTreeMap<String, Option<String>>| {
            schema
                .into_iter()
                .map(|(name, sql)| {
                    let words = sql.map(|sql| sql.split_whitespace().collect::<String>());
                    (name, words)
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        assert_eq!(squeeze(schema(&connection)), squeeze(expected));

        let sound: String = connection
            .query_row("PRAGMA integrity_check", [], sql_row::scalar)
            .unwrap();
        assert_eq!(sound, "ok");
        let dangling: i64 = connection
            .query_row(
                "SELECT count(*) FROM pragma_foreign_key_check",
                [],
                sql_row::scalar,
            )
            .unwrap();
        assert_eq!(dangling, 0);
        let enforced: bool = connection
            .query_row("PRAGMA foreign_keys", [], sql_row::scalar)
            .unwrap();
        assert!(enforced);
    }

    /// A row of `table` said by `kind` through a session.
    fn said(table: &str, kind: &str) -> String {
        let session = "X'7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c'";
        match table {
            "metadata_edit" => format!(
                "INSERT INTO metadata_edit
                   (entity_kind, entity_id, field, value, actor_kind, actor_session_pid, edited_at_ms, rev)
                 VALUES ('artist', 2, 'name', 'Glass Harbour', '{kind}', {session}, 1, 8)"
            ),
            "identity_decision" => format!(
                "INSERT INTO identity_decision
                   (action, source_item_id, method, resolver_version, normalizer_version,
                    evidence_json, actor_kind, actor_session_pid, decided_at_ms, rev)
                 VALUES ('unbind', 3, 'user', 2, 1, '{{}}', '{kind}', {session}, 1, 8)"
            ),
            "identity_exclusion" => format!(
                "INSERT INTO identity_exclusion
                   (source_item_id, recording_id, actor_kind, actor_session_pid, created_at_ms, rev)
                 VALUES (2, 1, '{kind}', {session}, 1, 8)"
            ),
            "listener_rating" => format!(
                "INSERT INTO listener_rating
                   (listener_id, recording_id, kind, value, actor_kind, actor_session_pid,
                    rated_at_ms, rev)
                 VALUES (1, 1, 'rating', 40, '{kind}', {session}, 1, 8)"
            ),
            "answer" => format!(
                "INSERT INTO answer
                   (public_id, verb, actor_kind, actor_session_pid, answered_at_ms, layout_version,
                    reader_version, proposer_version, evidence_json, before_json, rev)
                 VALUES (randomblob(16), 'apart', '{kind}', {session}, 1, 1, 1, 1, '{{}}', '{{}}', 8)"
            ),
            other => panic!("{other} records no one"),
        }
    }

    #[test]
    fn a_server_may_be_named_once_the_library_is_at_schema_ten_and_nothing_else_new_may() {
        let mut connection = Connection::open_in_memory().unwrap();
        at_schema_nine(&mut connection);
        for table in ATTRIBUTED {
            let refused = connection.execute(&said(table, "server"), []);
            assert!(refused.is_err(), "{table} at schema 9");
        }
        run(&mut connection, &LIBRARY[..10], &FixedClock::at(2_000)).unwrap();
        for table in ATTRIBUTED {
            for (kind, taken) in [
                ("server", true),
                ("resolver", table == "identity_decision"),
                ("rule", table == "answer"),
                ("somebody", false),
            ] {
                let transaction = connection.transaction().unwrap();
                let said = transaction.execute(&said(table, kind), []);
                assert_eq!(said.is_ok(), taken, "{table} of {kind}: {said:?}");
                if taken {
                    let kept = ActorRow::query_one(
                        &transaction,
                        &format!("FROM {table} ORDER BY id DESC LIMIT 1"),
                        [],
                    )
                    .unwrap();
                    assert_eq!(
                        (kept.actor_kind, kept.actor_session_pid),
                        (kind.to_owned(), [0x7c; 16])
                    );
                }
            }
        }
    }

    #[test]
    fn what_was_immutable_before_servers_were_attributed_still_is() {
        let mut connection = Connection::open_in_memory().unwrap();
        at_schema_nine(&mut connection);
        run(&mut connection, &LIBRARY[..10], &FixedClock::at(2_000)).unwrap();
        let before = rows(&connection);
        for refused in [
            "UPDATE identity_decision SET actor_kind = 'server' WHERE id = 4",
            "DELETE FROM identity_decision WHERE id = 8",
            "UPDATE listener_rating SET actor_kind = 'server' WHERE id = 3",
            "DELETE FROM listener_rating WHERE id = 3",
            "UPDATE answer SET actor_kind = 'server' WHERE id = 1",
            "DELETE FROM answer WHERE id = 7",
            "INSERT OR REPLACE INTO answer SELECT * FROM answer WHERE id = 7",
            // A second undo of one answer, and an undo of an undo.
            "INSERT INTO answer SELECT 20, randomblob(16), verb, kind, proposal_public_id,
               proposal_fingerprint, candidate, undoes_answer_id, actor_kind, actor_session_pid,
               answered_at_ms, layout_version, reader_version, proposer_version, evidence_json,
               before_json, rev FROM answer WHERE id = 5",
            "INSERT INTO answer SELECT 21, randomblob(16), verb, kind, proposal_public_id,
               proposal_fingerprint, candidate, 5, actor_kind, actor_session_pid,
               answered_at_ms, layout_version, reader_version, proposer_version, evidence_json,
               before_json, rev FROM answer WHERE id = 5",
            // The triggers of other tables that read answer.
            "UPDATE answer_value SET withdrawn_by_answer_id = NULL WHERE id = 2",
            "UPDATE answer_value SET withdrawn_by_answer_id = 5 WHERE id = 1",
            "INSERT INTO answer_value (answer_id, source_item_id, field, ordinal, value, origin, rev)
             VALUES (2, 2, 'album', 0, 'x', 'catalogue', 8)",
            "INSERT INTO answer_rule (answer_id, kind, rev) VALUES (1, 'stop_asking', 8)",
            // One edit of a field in force, and foreign keys both ways.
            "INSERT INTO metadata_edit (entity_kind, entity_id, field, value, actor_kind,
               edited_at_ms, rev) VALUES ('recording', 1, 'title', 'x', 'server', 1, 8)",
            "INSERT INTO answer_dependency (answer_id, depends_on_answer_id, rev) VALUES (1, 99, 8)",
            "INSERT INTO identity_exclusion (source_item_id, recording_id, actor_kind,
               created_at_ms, rev) VALUES (99, 1, 'server', 1, 8)",
        ] {
            let said = connection.execute(refused, []);
            assert!(said.is_err(), "{refused}");
        }
        assert_eq!(rows(&connection), before);
    }

    #[test]
    fn migration_15_migrates_legacy_tables_and_enforces_invariants() {
        let mut connection = Connection::open_in_memory().unwrap();
        at_schema_nine(&mut connection);
        run(&mut connection, &LIBRARY[..14], &FixedClock::at(2_000)).unwrap();

        // Seed additional legacy rows not present in 0009.sql so every branch
        // of migration 0015 is exercised.
        let owner_decision: i64 = connection
            .query_row(
                "SELECT id FROM identity_decision WHERE actor_kind <> 'resolver' LIMIT 1",
                [],
                sql_row::scalar,
            )
            .unwrap();
        let resolver_decision: i64 = connection
            .query_row(
                "SELECT id FROM identity_decision WHERE actor_kind = 'resolver' LIMIT 1",
                [],
                sql_row::scalar,
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO alias_observation
                   (scope, name_a, name_b, spelling_a, spelling_b, normalizer_version,
                    decision_id, observed_at_ms, rev)
                 VALUES
                   ('artist', 'a wren', 'ada wren', 'A. Wren', 'Ada Wren', 2, ?1, 100, 8),
                   ('artist', 'moss', 'moss arcade', 'Moss', 'Moss Arcade', 2, ?2, 100, 8)",
                (owner_decision, resolver_decision),
            )
            .unwrap();
        connection
            .execute_batch(
                "UPDATE release_group
                 SET presentation = 'expanded', preferred_release_id = 1 WHERE id = 1;
                 UPDATE release SET chosen_release_group_id = 1 WHERE id = 1;
                 UPDATE artist SET redirect_to_id = 1, canonical_id = 1 WHERE id = 2;
                 INSERT INTO identity_decision
                   (id, action, source_item_id, method, resolver_version, normalizer_version,
                    evidence_json, actor_kind, decided_at_ms, rev)
                 VALUES
                   (9, 'unbind', 2, 'tags_duration', 2, 1,
                    '{\"withheld\":{\"cause\":\"other_album\",\"item\":1,\"recording\":1}}',
                    'resolver', 1794776470000, 7);
                 INSERT INTO release_group
                   (id, public_id, display_primary_type, display_secondary_types_json, rev)
                 VALUES (3, X'53535353535353535353535353535353', 'album', '[]', 5);
                 INSERT INTO answer
                   (id, public_id, verb, kind, proposal_public_id, proposal_fingerprint, candidate,
                    actor_kind, answered_at_ms, layout_version, reader_version, proposer_version,
                    evidence_json, before_json, rev)
                 VALUES
                   (8, X'a0a0a0a0a0a0a0a0a0a0a0a0a0a0a008', 'confirm', 'album',
                    X'b0b0b0b0b0b0b0b0b0b0b0b0b0b0b008', 'fp8', 'group-1', 'person',
                    1794776470000, 1, 1, 1, '{}',
                    '{\"items\":[{\"item\":1,\"recording\":1,\"appearance\":1,\
\"release\":1,\"group\":3}]}', 7);
                 INSERT INTO recording
                   (id, public_id, redirect_to_id, canonical_id, display_title,
                    display_artist_credit_id, rev)
                 VALUES
                   (3, X'43434343434343434343434343434343', 2, 1, 'Paper Kites (Alt)', 1, 7),
                   (4, X'44444444444444444444444444444444', NULL, 4, 'Emptied Song', 1, 7);
                 UPDATE recording SET redirect_to_id = 1, canonical_id = 1, rev = 5 WHERE id = 2;
                 INSERT INTO answer_redirect (id, answer_id, entity, row_id, to_id, rev)
                 VALUES (2, 1, 'recording', 2, 1, 5);
                 INSERT INTO identity_decision
                   (id, action, entity_kind, entity_id, target_entity_id, method, resolver_version,
                    normalizer_version, evidence_json, actor_kind, actor_session_pid,
                    decided_at_ms, rev)
                 VALUES
                   (10, 'merge', 'recording', 3, 2, 'user', 2, 1, '{}', 'agent',
                    X'6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b', 1794776471000, 7);
                 INSERT INTO source_item
                   (id, public_id, source_instance_id, item_kind, provider_key,
                    retired_at_ms, first_seen_at_ms, rev)
                 VALUES
                   (4, X'94949494949494949494949494949494', 1, 'file',
                    'Retired/01.flac', 200, 10, 7);
                 INSERT INTO identity_decision
                   (id, action, source_item_id, method, resolver_version, normalizer_version,
                    evidence_json, actor_kind, decided_at_ms, rev)
                 VALUES
                   (11, 'bind', 1, 'new', 2, 1, '{}', 'resolver', 50, 7),
                   (12, 'bind', 4, 'new', 2, 1, '{}', 'resolver', 60, 7);
                 INSERT INTO assignment
                   (id, source_item_id, recording_id, appearance_id, decision_id,
                    effective_from_ms, superseded_at_ms, rev)
                 VALUES
                   (4, 1, 4, NULL, 11, 50, 100, 7),
                   (5, 4, 4, NULL, 12, 60, NULL, 7);
                 UPDATE source_item SET current_recording_id = 2 WHERE id = 3;
                 INSERT INTO recording
                   (id, public_id, redirect_to_id, canonical_id, display_title,
                    display_artist_credit_id, rev)
                 VALUES
                   (5, X'45454545454545454545454545454545', 1, 1, 'Null Session Merge', 1, 7);
                 INSERT INTO identity_decision
                   (id, action, entity_kind, entity_id, target_entity_id, method, resolver_version,
                    normalizer_version, evidence_json, actor_kind, actor_session_pid,
                    decided_at_ms, rev)
                 VALUES
                   (13, 'merge', 'recording', 5, 1, 'user', 2, 1, '{}', 'person',
                    NULL, 1794776472000, 7);
                 INSERT INTO metadata_edit
                   (id, entity_kind, entity_id, field, value, ordinal, actor_kind,
                    actor_session_pid, edited_at_ms, withdrawn_at_ms, rev)
                 VALUES
                   (12, 'recording', 1, 'title', 'Withdrawn By Agent', 0, 'person',
                    X'5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a', 1794776430000, 1794776460000, 7);",
            )
            .unwrap();

        let migrated = run(&mut connection, &LIBRARY[..15], &FixedClock::at(3_000)).unwrap();
        assert_eq!((migrated.applied, migrated.version), (1, 15));

        let sound: String = connection
            .query_row("PRAGMA integrity_check", [], sql_row::scalar)
            .unwrap();
        assert_eq!(sound, "ok");
        let dangling: i64 = connection
            .query_row(
                "SELECT count(*) FROM pragma_foreign_key_check",
                [],
                sql_row::scalar,
            )
            .unwrap();
        assert_eq!(dangling, 0);

        // `history_input_revision` was backfilled from `rev`.
        let rev: i64 = connection
            .query_row(
                "SELECT rev FROM library_meta WHERE id = 1",
                [],
                sql_row::scalar,
            )
            .unwrap();
        let history_rev: i64 = connection
            .query_row(
                "SELECT history_input_revision FROM library_meta WHERE id = 1",
                [],
                sql_row::scalar,
            )
            .unwrap();
        assert_eq!(history_rev, rev);

        // All 10 legacy tables are dropped.
        let present = tables(&connection);
        for legacy in [
            "answer",
            "answer_value",
            "answer_rule",
            "answer_join",
            "answer_dependency",
            "answer_redirect",
            "metadata_edit",
            "identity_exclusion",
            "alias_observation",
        ] {
            assert!(!present.iter().any(|t| t == legacy), "still has {legacy}");
        }

        // Entity registry contains every catalog row with remapped IDs.
        let entity_count: i64 = connection
            .query_row("SELECT count(*) FROM entity", [], sql_row::scalar)
            .unwrap();
        let catalog_count: i64 = connection
            .query_row(
                "SELECT (SELECT count(*) FROM artist)
                      + (SELECT count(*) FROM recording)
                      + (SELECT count(*) FROM release_group)
                      + (SELECT count(*) FROM release)
                      + (SELECT count(*) FROM track_appearance)",
                [],
                sql_row::scalar,
            )
            .unwrap();
        assert_eq!(entity_count, catalog_count);

        // Only the owner alias migrated (resolver aliases are dropped).
        let alias_count: i64 = connection
            .query_row(
                "SELECT count(*) FROM curation_decision WHERE kind = 'alias'",
                [],
                sql_row::scalar,
            )
            .unwrap();
        assert_eq!(alias_count, 1);

        // Migrated manual redirect, release_group_choice, presentation, preferred_release.
        for kind in [
            "confirm",
            "withdraw",
            "metadata_edit",
            "exclude",
            "alias",
            "entity_merge",
            "release_group_choice",
            "group_presentation",
            "group_preferred_release",
        ] {
            let count: i64 = connection
                .query_row(
                    "SELECT count(*) FROM curation_decision WHERE kind = ?1",
                    [kind],
                    sql_row::scalar,
                )
                .unwrap();
            assert!(count >= 1, "expected migrated {kind} decision");
        }

        // Entity successor carries the manual artist redirect (2*8+1=17 -> 1*8+1=9).
        let succ: i64 = connection
            .query_row(
                "SELECT successor_id FROM entity_successor
                 WHERE entity_id = 17 AND kind = 'artist'",
                [],
                sql_row::scalar,
            )
            .unwrap();
        assert_eq!(succ, 9);

        // `identity_decision.evidence_json` remaps `$.withheld.recording` (1 -> 1*8+2 = 10).
        let withheld_rec: i64 = connection
            .query_row(
                "SELECT CAST(json_extract(evidence_json, '$.withheld.recording') AS INTEGER)
                 FROM identity_decision WHERE id = 9",
                [],
                sql_row::scalar,
            )
            .unwrap();
        assert_eq!(withheld_rec, 10);

        // Standing `answer.before_json` seeds `entity_emptied_memory` for emptied
        // release_group 3 (3*8+3 = 27).
        let emptied_group_item: i64 = connection
            .query_row(
                "SELECT source_item_id FROM entity_emptied_memory WHERE entity_id = 27",
                [],
                sql_row::scalar,
            )
            .unwrap();
        assert_eq!(emptied_group_item, 1);

        // Manual recording merge 3 -> 2 (26 -> 18) preserves immediate target and
        // agent attribution, excludes answer-owned 2 -> 1 (18), while entity_successor
        // flattens both 26 and 18 to canonical recording 1 (10).
        let merge_target: i64 = connection
            .query_row(
                "SELECT CAST(json_extract(record, '$.toEntityId') AS INTEGER)
                 FROM curation_decision
                 WHERE kind = 'entity_merge'
                   AND CAST(json_extract(record, '$.fromEntityId') AS INTEGER) = 26",
                [],
                sql_row::scalar,
            )
            .unwrap();
        assert_eq!(merge_target, 18);
        let merge_actor_kind: String = connection
            .query_row(
                "SELECT actor_kind FROM curation_decision
                 WHERE kind = 'entity_merge'
                   AND CAST(json_extract(record, '$.fromEntityId') AS INTEGER) = 26",
                [],
                sql_row::scalar,
            )
            .unwrap();
        let merge_session: [u8; 16] = connection
            .query_row(
                "SELECT actor_session_uuid FROM curation_decision
                 WHERE kind = 'entity_merge'
                   AND CAST(json_extract(record, '$.fromEntityId') AS INTEGER) = 26",
                [],
                sql_row::scalar,
            )
            .unwrap();
        assert_eq!(
            (merge_actor_kind.as_str(), merge_session),
            ("agent", [0x6b; 16])
        );
        let answer_owned_merge: i64 = connection
            .query_row(
                "SELECT count(*) FROM curation_decision
                 WHERE kind = 'entity_merge'
                   AND CAST(json_extract(record, '$.fromEntityId') AS INTEGER) = 18",
                [],
                sql_row::scalar,
            )
            .unwrap();
        assert_eq!(answer_owned_merge, 0);
        for from in [18_i64, 26] {
            let flat: i64 = connection
                .query_row(
                    "SELECT successor_id FROM entity_successor WHERE entity_id = ?1",
                    [from],
                    sql_row::scalar,
                )
                .unwrap();
            assert_eq!(flat, 10);
        }

        // `entity_emptied_memory` for recording 4 (4*8+2 = 34) remembers file 4
        // (retired at 200), not file 1 (superseded earlier at 100).
        let emptied_rec_count: i64 = connection
            .query_row(
                "SELECT count(*) FROM entity_emptied_memory WHERE entity_id = 34",
                [],
                sql_row::scalar,
            )
            .unwrap();
        assert_eq!(emptied_rec_count, 1);
        let emptied_rec_item: i64 = connection
            .query_row(
                "SELECT source_item_id FROM entity_emptied_memory WHERE entity_id = 34",
                [],
                sql_row::scalar,
            )
            .unwrap();
        assert_eq!(emptied_rec_item, 4);

        // Stale legacy `source_item.current_recording_id` on scrobble_subject 3
        // (seeded as 2 while live assignment points to recording 1) is recomputed
        // to canonical recording 1 (1*8+2 = 10).
        let recomputed_rec: i64 = connection
            .query_row(
                "SELECT current_recording_id FROM source_item WHERE id = 3",
                [],
                sql_row::scalar,
            )
            .unwrap();
        assert_eq!(recomputed_rec, 10);

        // Matched manual merge with NULL session (recording 5 -> 1, 42 -> 10) keeps
        // NULL session instead of inheriting rev 7's agent session.
        let null_merge_actor: String = connection
            .query_row(
                "SELECT actor_kind FROM curation_decision
                 WHERE kind = 'entity_merge'
                   AND CAST(json_extract(record, '$.fromEntityId') AS INTEGER) = 42",
                [],
                sql_row::scalar,
            )
            .unwrap();
        let null_merge_session: Option<Vec<u8>> = connection
            .query_row(
                "SELECT actor_session_uuid FROM curation_decision
                 WHERE kind = 'entity_merge'
                   AND CAST(json_extract(record, '$.fromEntityId') AS INTEGER) = 42",
                [],
                sql_row::scalar,
            )
            .unwrap();
        assert_eq!(null_merge_actor, "person");
        assert_eq!(null_merge_session, None);

        // Withdrawn metadata_edit 12 (created by person 5a..5a, withdrawn at rev 7 by
        // agent 6b..6b) attributes the withdrawal to rev 7's agent + session while
        // keeping the edit itself on the original person.
        let edit_12_id: i64 = connection
            .query_row(
                "SELECT id FROM curation_decision
                 WHERE kind = 'metadata_edit'
                   AND json_extract(record, '$.value') = 'Withdrawn By Agent'",
                [],
                sql_row::scalar,
            )
            .unwrap();
        let edit_12_actor: String = connection
            .query_row(
                "SELECT actor_kind FROM curation_decision WHERE id = ?1",
                [edit_12_id],
                sql_row::scalar,
            )
            .unwrap();
        let withdraw_12_actor: String = connection
            .query_row(
                "SELECT actor_kind FROM curation_decision WHERE withdraws_id = ?1",
                [edit_12_id],
                sql_row::scalar,
            )
            .unwrap();
        let withdraw_12_session: [u8; 16] = connection
            .query_row(
                "SELECT actor_session_uuid FROM curation_decision WHERE withdraws_id = ?1",
                [edit_12_id],
                sql_row::scalar,
            )
            .unwrap();
        assert_eq!(edit_12_actor, "person");
        assert_eq!(
            (withdraw_12_actor.as_str(), withdraw_12_session),
            ("agent", [0x6b; 16])
        );

        // Composite FK rejects cross-kind successor (artist -> recording).
        let cross_kind = connection.execute(
            "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
             VALUES (9, 'artist', 10, 9)",
            [],
        );
        assert!(cross_kind.is_err());

        // `curation_decision` CHECK constraints, unique withdrawal, and triggers.
        let withdraw_id: i64 = connection
            .query_row(
                "SELECT id FROM curation_decision WHERE kind = 'withdraw' LIMIT 1",
                [],
                sql_row::scalar,
            )
            .unwrap();
        let already_withdrawn: i64 = connection
            .query_row(
                "SELECT withdraws_id FROM curation_decision WHERE id = ?1",
                [withdraw_id],
                sql_row::scalar,
            )
            .unwrap();
        let non_withdraw_id: i64 = connection
            .query_row(
                "SELECT id FROM curation_decision WHERE kind = 'alias' LIMIT 1",
                [],
                sql_row::scalar,
            )
            .unwrap();

        for invalid in [
            // actor origin without actor_kind
            "INSERT INTO curation_decision
               (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
             VALUES (randomblob(16), 'alias', 'actor', NULL, '{}', 1, 9)"
                .to_owned(),
            // resolver origin with actor_kind
            "INSERT INTO curation_decision
               (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
             VALUES (randomblob(16), 'alias', 'resolver', 'person', '{}', 1, 9)"
                .to_owned(),
            // rule origin with actor_session_uuid
            "INSERT INTO curation_decision
               (public_uuid, kind, decision_origin, actor_kind, actor_session_uuid,
                record, decided_at_ms, rev)
             VALUES (randomblob(16), 'alias', 'rule', NULL, randomblob(16), '{}', 1, 9)"
                .to_owned(),
            // withdraw without withdraws_id
            "INSERT INTO curation_decision
               (public_uuid, kind, decision_origin, actor_kind, record,
                withdraws_id, decided_at_ms, rev)
             VALUES (randomblob(16), 'withdraw', 'actor', 'person', '{}', NULL, 1, 9)"
                .to_owned(),
            // non-withdraw with withdraws_id
            format!(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record,
                    withdraws_id, decided_at_ms, rev)
                 VALUES
                   (randomblob(16), 'alias', 'actor', 'person', '{{}}', {non_withdraw_id}, 1, 9)"
            ),
            // double-withdraw
            format!(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record,
                    withdraws_id, decided_at_ms, rev)
                 VALUES
                   (randomblob(16), 'withdraw', 'actor', 'person', '{{}}',
                    {already_withdrawn}, 1, 9)"
            ),
            // withdrawing a withdraw
            format!(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record,
                    withdraws_id, decided_at_ms, rev)
                 VALUES
                   (randomblob(16), 'withdraw', 'actor', 'person', '{{}}', {withdraw_id}, 1, 9)"
            ),
        ] {
            let res = connection.execute(&invalid, []);
            assert!(res.is_err(), "expected CHECK/trigger failure: {invalid}");
        }

        // Immutability triggers under PRAGMA recursive_triggers = ON.
        connection
            .execute_batch("PRAGMA recursive_triggers = ON")
            .unwrap();
        let origin_entity: i64 = connection
            .query_row(
                "SELECT entity_id FROM entity_origin_memory LIMIT 1",
                [],
                sql_row::scalar,
            )
            .unwrap();
        for forbidden in [
            "UPDATE entity SET rev = 99 WHERE id = 9".to_owned(),
            "DELETE FROM entity WHERE id = 9".to_owned(),
            "INSERT OR REPLACE INTO entity SELECT * FROM entity WHERE id = 9".to_owned(),
            format!("UPDATE entity_origin_memory SET rev = 99 WHERE entity_id = {origin_entity}"),
            format!("DELETE FROM entity_origin_memory WHERE entity_id = {origin_entity}"),
            format!(
                "INSERT OR REPLACE INTO entity_origin_memory
                 SELECT * FROM entity_origin_memory WHERE entity_id = {origin_entity} LIMIT 1"
            ),
            format!("UPDATE curation_decision SET rev = 99 WHERE id = {non_withdraw_id}"),
            format!("DELETE FROM curation_decision WHERE id = {non_withdraw_id}"),
            format!(
                "INSERT OR REPLACE INTO curation_decision
                 SELECT * FROM curation_decision WHERE id = {non_withdraw_id}"
            ),
        ] {
            let res = connection.execute(&forbidden, []);
            assert!(res.is_err(), "expected immutability trigger: {forbidden}");
        }
    }

    #[test]
    fn migration_15_refuses_nonzero_ordinal_metadata_edit() {
        let mut connection = Connection::open_in_memory().unwrap();
        at_schema_nine(&mut connection);
        run(&mut connection, &LIBRARY[..14], &FixedClock::at(2_000)).unwrap();
        connection
            .execute(
                "INSERT INTO metadata_edit
                   (entity_kind, entity_id, field, value, ordinal, actor_kind, edited_at_ms, rev)
                 VALUES ('recording', 1, 'genre', 'Post-Rock', 1, 'person', 1794776470000, 7)",
                [],
            )
            .unwrap();
        assert!(run(&mut connection, LIBRARY, &FixedClock::at(3_000)).is_err());
        let version: i64 = connection
            .query_row(
                "SELECT max(version) FROM schema_migration",
                [],
                sql_row::scalar,
            )
            .unwrap();
        assert_eq!(version, 14);
    }

    #[test]
    fn migration_16_adds_catalog_revisions_facts_and_drops_legacy_tables() {
        let mut connection = Connection::open_in_memory().unwrap();
        at_schema_nine(&mut connection);
        run(&mut connection, &LIBRARY[..15], &FixedClock::at(2_000)).unwrap();
        let migrated = run(&mut connection, LIBRARY, &FixedClock::at(3_000)).unwrap();
        assert_eq!((migrated.applied, migrated.version), (1, 16));

        let sound: String = connection
            .query_row("PRAGMA integrity_check", [], sql_row::scalar)
            .unwrap();
        assert_eq!(sound, "ok");
        let dangling: i64 = connection
            .query_row(
                "SELECT count(*) FROM pragma_foreign_key_check",
                [],
                sql_row::scalar,
            )
            .unwrap();
        assert_eq!(dangling, 0);

        let rev: i64 = connection
            .query_row(
                "SELECT rev FROM library_meta WHERE id = 1",
                [],
                sql_row::scalar,
            )
            .unwrap();
        let cat_rev: i64 = connection
            .query_row(
                "SELECT catalog_revision FROM library_meta WHERE id = 1",
                [],
                sql_row::scalar,
            )
            .unwrap();
        let proj_rev: i64 = connection
            .query_row(
                "SELECT projected_catalog_revision FROM library_meta WHERE id = 1",
                [],
                sql_row::scalar,
            )
            .unwrap();
        assert_eq!(cat_rev, rev);
        assert_eq!(proj_rev, 0);

        let present = tables(&connection);
        for legacy in [
            "proposal_evidence",
            "proposal_candidate",
            "proposal_item",
            "proposal",
            "evidence_claim",
            "evidence_disc_item",
            "evidence_disc",
            "metadata_claim",
            "identifier_claim",
            "metadata_source",
        ] {
            assert!(!present.iter().any(|t| t == legacy), "still has {legacy}");
        }
        assert!(present.iter().any(|t| t == "source_item_facts"));

        assert!(
            connection
                .execute("DELETE FROM schema_migration WHERE version = 16", [])
                .is_err()
        );
        assert!(
            connection
                .execute(
                    "UPDATE schema_migration SET name = 'tampered' WHERE version = 16",
                    [],
                )
                .is_err()
        );
    }

    #[test]
    fn migration_16_backfills_only_file_tags_and_inferred_claims_matching_extract() {
        use ritornel_domain::extract::{Claim, EXTRACTOR_VERSION, extract};
        use ritornel_domain::payload::{Audio, PAYLOAD_VERSION, Payload, Tag};

        let mut connection = Connection::open_in_memory().unwrap();
        at_schema_nine(&mut connection);
        run(&mut connection, &LIBRARY[..15], &FixedClock::at(2_000)).unwrap();

        let source_id: i64 = connection
            .query_row(
                "SELECT id FROM source_instance ORDER BY id LIMIT 1",
                [],
                sql_row::scalar,
            )
            .unwrap();
        let rev: i64 = connection
            .query_row(
                "SELECT rev FROM library_meta WHERE id = 1",
                [],
                sql_row::scalar,
            )
            .unwrap();
        for (kind, prec) in [
            ("file_tags", 40),
            ("inferred", 60),
            ("musicbrainz", 20),
            ("user", 10),
        ] {
            connection
                .execute(
                    "INSERT OR IGNORE INTO metadata_source (kind, precedence, rev)
                     VALUES (?1, ?2, ?3)",
                    (kind, prec, rev),
                )
                .unwrap();
        }
        let src_of = |conn: &Connection, kind: &str| -> i64 {
            conn.query_row(
                "SELECT id FROM metadata_source WHERE kind = ?1",
                [kind],
                sql_row::scalar,
            )
            .unwrap()
        };
        let (ms_file, ms_inf, ms_mb, ms_user) = (
            src_of(&connection, "file_tags"),
            src_of(&connection, "inferred"),
            src_of(&connection, "musicbrainz"),
            src_of(&connection, "user"),
        );

        let tag = |k: &str, v: &str| Tag {
            key: k.to_owned(),
            block: Some("vorbis".to_owned()),
            sub: None,
            values: vec![v.to_owned()],
            binary_len: None,
        };
        let payload_one = Payload {
            v: PAYLOAD_VERSION,
            path: "Artist/Album/01 - Track One.flac".to_owned(),
            size: 100_000,
            mtime_ms: 1_000,
            container: Some("flac".to_owned()),
            audio: Some(Audio {
                hash_scheme: 1,
                hash: "11".repeat(32),
                codec: "flac".to_owned(),
                sample_rate: Some(44_100),
                channels: Some(2),
                bits: Some(16),
                duration_ms: 180_000,
                packets: 10,
                payload_bytes: 99_000,
                flac_md5: None,
                opus_output_gain_q8: None,
            }),
            tags: vec![
                tag("ARTIST", "Amber"),
                tag("ALBUM", "Field"),
                tag("ORIGINALDATE", "1999-05-01"),
                tag(
                    "MUSICBRAINZ_TRACKID",
                    "11111111-1111-1111-1111-111111111111",
                ),
            ],
            pictures: Vec::new(),
            folder_images: Vec::new(),
            error: None,
        };
        let expected_claims = extract(&payload_one);
        assert!(
            expected_claims
                .iter()
                .any(|c| c.identifier && c.name == "mb_recording")
        );
        assert!(
            expected_claims
                .iter()
                .any(|c| c.source == ritornel_domain::Source::Inferred)
        );

        let make_item = |pid: [u8; 16], key: &str, hash: [u8; 32], payload: &str| -> (i64, i64) {
            connection
                .execute(
                    "INSERT INTO source_item
                       (public_id, source_instance_id, item_kind, provider_key,
                        first_seen_at_ms, rev)
                     VALUES (?1, ?2, 'file', ?3, 1000, ?4)",
                    (pid, source_id, key, rev),
                )
                .unwrap();
            let item = connection.last_insert_rowid();
            connection
                .execute(
                    "INSERT INTO source_item_revision
                       (source_item_id, revision_no, payload_hash, payload_json,
                        observed_at_ms, rev)
                     VALUES (?1, 1, ?2, ?3, 1000, ?4)",
                    (item, hash, payload, rev),
                )
                .unwrap();
            let rev_id = connection.last_insert_rowid();
            connection
                .execute(
                    "UPDATE source_item SET current_revision_id = ?1 WHERE id = ?2",
                    (rev_id, item),
                )
                .unwrap();
            (item, rev_id)
        };

        let (item1, rev1) = make_item(
            [0xA1; 16],
            &payload_one.path,
            [0xB1; 32],
            &serde_json::to_string(&payload_one).unwrap(),
        );
        for c in &expected_claims {
            let ms = match c.source {
                ritornel_domain::Source::FileTags => ms_file,
                ritornel_domain::Source::Inferred => ms_inf,
            };
            if c.identifier {
                connection
                    .execute(
                        "INSERT INTO identifier_claim
                           (source_item_id, revision_id, extractor_version, scope, namespace,
                            value, ordinal, metadata_source_id, rev)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                        (
                            item1,
                            rev1,
                            EXTRACTOR_VERSION,
                            c.scope.as_str(),
                            &c.name,
                            &c.value,
                            c.ordinal,
                            ms,
                            rev,
                        ),
                    )
                    .unwrap();
            } else {
                connection
                    .execute(
                        "INSERT INTO metadata_claim
                           (source_item_id, revision_id, extractor_version, scope, field,
                            value, ordinal, metadata_source_id, rev)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                        (
                            item1,
                            rev1,
                            EXTRACTOR_VERSION,
                            c.scope.as_str(),
                            &c.name,
                            &c.value,
                            c.ordinal,
                            ms,
                            rev,
                        ),
                    )
                    .unwrap();
            }
        }
        // Seed non-file sources on rev1 that migration 0016 must skip.
        for (ms, field, val) in [
            (ms_mb, "title", "MB Override"),
            (ms_user, "album", "User Note"),
        ] {
            connection
                .execute(
                    "INSERT INTO metadata_claim
                       (source_item_id, revision_id, extractor_version, scope, field,
                        value, ordinal, metadata_source_id, rev)
                     VALUES (?1, ?2, ?3, 'track_appearance', ?4, ?5, 0, ?6, ?7)",
                    (item1, rev1, EXTRACTOR_VERSION, field, val, ms, rev),
                )
                .unwrap();
        }
        // Seed rev2 with an `mbx` identifier (must NOT match literal `mb_`) and a
        // `musicbrainz` claim (must be excluded).
        let (item2, rev2) = make_item([0xA2; 16], "Artist/Album/02.flac", [0xB2; 32], "{}");
        connection
            .execute(
                "INSERT INTO identifier_claim
                   (source_item_id, revision_id, extractor_version, scope, namespace,
                    value, ordinal, metadata_source_id, rev)
                 VALUES (?1, ?2, ?3, 'recording', 'mbx', 'not-an-mbid', 0, ?4, ?5)",
                (item2, rev2, EXTRACTOR_VERSION, ms_file, rev),
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO metadata_claim
                   (source_item_id, revision_id, extractor_version, scope, field,
                    value, ordinal, metadata_source_id, rev)
                 VALUES (?1, ?2, ?3, 'release', 'original_date', '2001', 0, ?4, ?5)",
                (item2, rev2, EXTRACTOR_VERSION, ms_mb, rev),
            )
            .unwrap();
        // Seed mixed legacy `library_command` rows (a catalog write followed by
        // two later non-catalog commands) to verify `catalog_revision = rev`
        // upper-bound backfill stays <= `library_meta.catalog_revision`.
        let cmd_cat_rev_seed = rev;
        let cmd_non_cat_1 = rev + 1;
        let cmd_non_cat_2 = rev + 2;
        for (r, method) in [
            (cmd_non_cat_1, "history.import"),
            (cmd_non_cat_2, "ratings.set"),
        ] {
            connection
                .execute(
                    "INSERT INTO library_revision (rev, method, committed_at_ms)
                     VALUES (?1, ?2, 1000)",
                    (r, method),
                )
                .unwrap();
        }
        connection
            .execute(
                "UPDATE library_meta SET rev = ?1 WHERE id = 1",
                [cmd_non_cat_2],
            )
            .unwrap();
        for (cmd_id, fp, method, cmd_rev) in [
            (
                [0xC1; 16],
                [0xD1; 32],
                "corrections.confirm",
                cmd_cat_rev_seed,
            ),
            ([0xC2; 16], [0xD2; 32], "history.import", cmd_non_cat_1),
            ([0xC3; 16], [0xD3; 32], "ratings.set", cmd_non_cat_2),
        ] {
            connection
                .execute(
                    "INSERT INTO library_command
                       (command_id, request_fingerprint, method, result_json, rev, created_at_ms)
                     VALUES (?1, ?2, ?3, '{}', ?4, 1000)",
                    (cmd_id, fp, method, cmd_rev),
                )
                .unwrap();
        }

        run(&mut connection, LIBRARY, &FixedClock::at(3_000)).unwrap();

        sql_row! {
            struct FactsRow {
                claims_json: String,
                has_mbid: i64,
                has_original_date_year: i64,
            }
        }
        let row1 = FactsRow::query_one(
            &connection,
            "FROM source_item_facts WHERE revision_id = ?1",
            [rev1],
        )
        .unwrap();
        assert_eq!((row1.has_mbid, row1.has_original_date_year), (1, 1));
        let mut migrated1: Vec<Claim> = serde_json::from_str(&row1.claims_json).unwrap();
        let mut expected_sorted = expected_claims;
        let sort_key = |c: &Claim| {
            (
                c.identifier,
                c.scope.as_str().to_owned(),
                c.name.clone(),
                c.ordinal,
                c.source.as_str().to_owned(),
                c.value.clone(),
            )
        };
        migrated1.sort_by_key(sort_key);
        expected_sorted.sort_by_key(sort_key);
        assert_eq!(migrated1, expected_sorted);

        let row2 = FactsRow::query_one(
            &connection,
            "FROM source_item_facts WHERE revision_id = ?1",
            [rev2],
        )
        .unwrap();
        assert_eq!((row2.has_mbid, row2.has_original_date_year), (0, 0));
        let migrated2: Vec<Claim> = serde_json::from_str(&row2.claims_json).unwrap();
        assert_eq!(migrated2.len(), 1);
        assert_eq!(migrated2[0].name, "mbx");

        let meta_cat_rev: i64 = connection
            .query_row(
                "SELECT catalog_revision FROM library_meta WHERE id = 1",
                [],
                sql_row::scalar,
            )
            .unwrap();
        assert_eq!(meta_cat_rev, cmd_non_cat_2);
        for (cmd_id, expected_rev) in [
            ([0xC1; 16], cmd_cat_rev_seed),
            ([0xC2; 16], cmd_non_cat_1),
            ([0xC3; 16], cmd_non_cat_2),
        ] {
            let cmd_cat_rev: i64 = connection
                .query_row(
                    "SELECT catalog_revision FROM library_command WHERE command_id = ?1",
                    [cmd_id],
                    sql_row::scalar,
                )
                .unwrap();
            assert_eq!(cmd_cat_rev, expected_rev);
            assert!(cmd_cat_rev <= meta_cat_rev);
        }
    }
}
