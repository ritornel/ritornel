//! The migration runner: numbered SQL files that are only ever added to,
//! applied in order on the writer. See "Migrations" in
//! docs/internals/server.md.
//!
//! The ledger is the table `schema_migration`, which the first migration of
//! each database creates. A database's schema version is the highest number
//! in it.

use ritornel_domain::history::{Correction, Verb, excluded};
use ritornel_domain::key::ObservationKey;
use ritornel_domain::scrobble::same_track;
use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use sha2::{Digest, Sha256};

use crate::history_record::ScrobbleRecord;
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

    /// Only the pairing migration needs the domain's track comparison and
    /// correction rules. A backup may have no derived plays at all.
    fn execute(&self, connection: &Connection) -> rusqlite::Result<()> {
        if self.name != PAIR_SCROBBLES.name {
            return connection.execute_batch(self.sql);
        }
        let excluded = excluded(&exclusions(connection)?);
        let flags = FunctionFlags::SQLITE_UTF8
            | FunctionFlags::SQLITE_DETERMINISTIC
            | FunctionFlags::SQLITE_DIRECTONLY;
        connection.create_scalar_function("scrobble_matches", 4, flags, move |args| {
            if excluded.contains(&ObservationKey::from_raw(args.get(0)?)) {
                return Ok(false);
            }
            let record: ScrobbleRecord = serde_json::from_slice(args.get_raw(1).as_bytes()?)
                .map_err(|err| rusqlite::Error::UserFunctionError(Box::new(err)))?;
            Ok(same_track(
                &record.artist,
                &record.title,
                args.get_raw(2).as_str()?,
                args.get_raw(3).as_str()?,
            ))
        })?;
        let result = connection.execute_batch(self.sql);
        connection.remove_function("scrobble_matches", 4)?;
        result
    }
}

/// Both verbs name their targets explicitly. Each target of an adjustment
/// has the same observation key, so a revocation covers all of them.
fn exclusions(connection: &Connection) -> rusqlite::Result<Vec<Correction>> {
    sql_row! {
        struct Target {
            adjustment_id: i64,
            verb: String,
            target_observation_id: i64,
        }
    }
    let targets = "FROM history_adjustment_target
                   JOIN history_adjustment ON observation_id = adjustment_id
                   WHERE verb IN ('exclude', 'revoke')";
    let mut statement = connection.prepare(&Target::select_sql(targets))?;
    statement
        .query_map([], |row| {
            let target = Target::decode(row)?;
            Ok(Correction {
                observation: ObservationKey::from_raw(target.adjustment_id),
                verb: Verb::parse(&target.verb)
                    .ok_or_else(|| sql_row::unknown_word(1, "verb", &target.verb))?,
                targets: vec![ObservationKey::from_raw(target.target_observation_id)],
                window: None,
                recording: None,
            })
        })?
        .collect()
}

/// The migrations of `server.db`.
pub const SERVER: &[Migration] = &[Migration {
    version: 1,
    name: "0001_initial",
    sql: include_str!("../migrations/server/0001_initial.sql"),
}];

const PAIR_SCROBBLES: Migration = Migration {
    version: 2,
    name: "0002_pair_scrobbles",
    sql: include_str!("../migrations/library/0002_pair_scrobbles.sql"),
};

/// The migrations of `library.db`. A `v0.1` library is not migrated in
/// place: its ledger is not this one, and it is refused.
pub const LIBRARY: &[Migration] = &[
    Migration {
        version: 1,
        name: "0001_initial",
        sql: include_str!("../migrations/library/0001_initial.sql"),
    },
    PAIR_SCROBBLES,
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
    for (entry, migration) in recorded.iter().zip(&mut shipped) {
        let version = migration.version;
        if version != entry.version {
            return Err(Error::MigrationGap { missing: version });
        }
        if migration.checksum().as_slice() != entry.checksum {
            return Err(Error::ChangedMigration { version });
        }
    }
    Ok((known, recorded.len(), shipped.as_slice()))
}

/// Accepts an empty ledger or a prefix of the shipped migrations with matching checksums,
/// and says how many it holds.
pub fn check_compatible(connection: &Connection, migrations: &[Migration]) -> Result<usize, Error> {
    pending_slice(connection, migrations).map(|(_, recorded, _)| recorded)
}

/// Checks that an existing database is already at the newest of `migrations`
/// without applying any migrations or writing to the database.
pub fn verify(connection: &Connection, migrations: &[Migration]) -> Result<Migrated, Error> {
    let (version, recorded_count, remaining) = pending_slice(connection, migrations)?;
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
        version,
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
    let (version, _, remaining) = pending_slice(connection, migrations)?;
    let applied = remaining.len();
    if !remaining.is_empty() {
        // SQLite table rebuilds disable foreign keys outside the transaction.
        // Check them before each commit and restore enforcement even on failure.
        let enforced: bool = connection.query_row("PRAGMA foreign_keys", [], sql_row::scalar)?;
        connection.pragma_update(None, "foreign_keys", false)?;
        let result = apply(connection, remaining, clock);
        connection.pragma_update(None, "foreign_keys", enforced)?;
        result?;
    }
    Ok(Migrated { applied, version })
}

/// Applies each migration in a transaction of its own with its ledger row.
fn apply(
    connection: &mut Connection,
    migrations: &[Migration],
    clock: &dyn Clock,
) -> Result<(), Error> {
    for migration in migrations {
        let failed = |source| Error::MigrationFailed {
            version: migration.version,
            source,
        };
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failed)?;
        migration.execute(&transaction).map_err(failed)?;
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
    }
    Ok(())
}

/// The ledger, oldest first: each applied migration's number and checksum.
/// An empty database has none. A database with tables and no ledger is not
/// ours.
pub fn recorded(connection: &Connection) -> Result<Vec<MigrationRecord>, Error> {
    let ledger = "SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'schema_migration'";
    if !connection.prepare(ledger)?.exists([])? {
        let mut objects = connection.prepare("SELECT 1 FROM sqlite_schema")?;
        if objects.exists([])? {
            return Err(Error::ForeignDatabase);
        }
        return Ok(Vec::new());
    }
    Ok(MigrationRecord::query_all(
        connection,
        "FROM schema_migration ORDER BY version",
        [],
    )?)
}

#[cfg(test)]
mod tests {
    mod pair_scrobbles;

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
}
