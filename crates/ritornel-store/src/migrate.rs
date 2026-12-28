//! The migration runner: numbered SQL files that are only ever added to,
//! applied in order on the writer. See "Migrations" in
//! docs/internals/server.md.
//!
//! The ledger is the table `schema_migration`, which the first migration of
//! each database creates. A database's schema version is the highest number
//! in it.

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
pub const SERVER: &[Migration] = &[
    Migration {
        version: 1,
        name: "0001_initial",
        sql: include_str!("../migrations/server/0001_initial.sql"),
    },
    Migration {
        version: 2,
        name: "0002_server_typed_columns",
        sql: include_str!("../migrations/server/0002_server_typed_columns.sql"),
    },
    Migration {
        version: 3,
        name: "0003_picture_cache",
        sql: include_str!("../migrations/server/0003_picture_cache.sql"),
    },
    Migration {
        version: 4,
        name: "0004_provider_state",
        sql: include_str!("../migrations/server/0004_provider_state.sql"),
    },
];

/// The migrations of `library.db`. A `v0.1` library is not migrated in
/// place: its ledger is not this one, and it is refused.
pub const LIBRARY: &[Migration] = &[
    Migration {
        version: 1,
        name: "0001_initial",
        sql: include_str!("../migrations/library/0001_initial.sql"),
    },
    Migration {
        version: 2,
        name: "0002_delivery_pairing",
        sql: include_str!("../migrations/library/0002_delivery_pairing.sql"),
    },
    Migration {
        version: 3,
        name: "0003_release_identification",
        sql: include_str!("../migrations/library/0003_release_identification.sql"),
    },
    Migration {
        version: 4,
        name: "0004_artwork",
        sql: include_str!("../migrations/library/0004_artwork.sql"),
    },
    Migration {
        version: 5,
        name: "0005_nearest_release",
        sql: include_str!("../migrations/library/0005_nearest_release.sql"),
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

/// Accepts an empty ledger or a prefix of the shipped migrations with matching checksums,
/// and says how many it holds.
pub fn check_compatible(connection: &Connection, migrations: &[Migration]) -> Result<usize, Error> {
    pending_slice(connection, migrations).map(|(_, recorded, _)| recorded)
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

    // A migration that changes a table rebuilds it: a new table, the rows
    // copied, the old one dropped. SQLite's procedure for that turns foreign
    // keys off for the migration, which only works outside a transaction,
    // and checks them before the commit, so a migration can never leave a
    // dangling reference behind. They are on again whatever happens.
    let enforced: bool = connection.query_row("PRAGMA foreign_keys", [], sql_row::scalar)?;
    connection.pragma_update(None, "foreign_keys", false)?;
    let applied = apply(connection, shipped, clock);
    connection.pragma_update(None, "foreign_keys", enforced)?;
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

    #[test]
    fn server_v1_to_v2_migrates_entity_owned_keys_and_preserves_scalar_settings() {
        use crate::Id;

        let mut conn = Connection::open_in_memory().unwrap();
        let clock = FixedClock::at(1_760_000_000_000);
        assert_eq!(
            run(&mut conn, &SERVER[..1], &clock).unwrap(),
            Migrated {
                applied: 1,
                version: 1,
            }
        );

        let peer_with_player = Id::from_bytes([0x11; 16]);
        let peer_without_player = Id::from_bytes([0x12; 16]);
        let target_lib = Id::from_bytes([0x21; 16]);
        let due_obs = Id::from_bytes([0x31; 16]);
        let quarantined_obs = Id::from_bytes([0x32; 16]);
        let lib_tagged_obs = Id::from_bytes([0x33; 16]);
        let shutdown_obs = Id::from_bytes([0x34; 16]);
        let open_cleared_obs = Id::from_bytes([0x35; 16]);
        let player_a = Id::from_bytes([0x41; 16]);
        let job_uuid = Id::from_bytes([0x51; 16]);
        let job_cmd = Id::from_bytes([0x61; 16]);
        let renew_cmd = Id::from_bytes([0x62; 16]);
        let move_cmd = Id::from_bytes([0x63; 16]);
        let take_cmd = Id::from_bytes([0x64; 16]);
        let old_load_cmd = Id::from_bytes([0x65; 16]);
        let latest_load_cmd = Id::from_bytes([0x66; 16]);
        let plain_cmd = Id::from_bytes([0x67; 16]);

        // Seed sessions (local owner, active peer with player, revoked session of same peer,
        // active peer without player).
        conn.execute(
            "INSERT INTO session
               (public_uuid, actor_kind, label, is_local_owner, role, permissions_json,
                secret_token_hash, created_at_ms)
             VALUES (?1, 'person', 'local owner', 1, 'owner', '[]', ?2, 100)",
            ([0x01u8; 16], [0xa1u8; 32]),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session
               (public_uuid, actor_kind, label, role, permissions_json, secret_token_hash,
                peer_server_uuid, peer_public_key, created_at_ms, revoked_at_ms)
             VALUES (?1, 'server', 'desk', 'satellite', '[]', ?2, ?3, ?4, 100, 150)",
            (
                [0x02u8; 16],
                [0xa2u8; 32],
                peer_with_player.as_bytes(),
                [0xb1u8; 32],
            ),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session
               (public_uuid, actor_kind, label, role, permissions_json, secret_token_hash,
                peer_server_uuid, peer_public_key, created_at_ms)
             VALUES (?1, 'server', 'desk', 'satellite', '[]', ?2, ?3, ?4, 200)",
            (
                [0x03u8; 16],
                [0xa3u8; 32],
                peer_with_player.as_bytes(),
                [0xb1u8; 32],
            ),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session
               (public_uuid, actor_kind, label, role, permissions_json, secret_token_hash,
                peer_server_uuid, peer_public_key, created_at_ms)
             VALUES (?1, 'server', 'studio', 'satellite', '[]', ?2, ?3, ?4, 200)",
            (
                [0x04u8; 16],
                [0xa4u8; 32],
                peer_without_player.as_bytes(),
                [0xb2u8; 32],
            ),
        )
        .unwrap();

        // Seed Last.fm service session (scrobbling on, refused).
        conn.execute(
            "INSERT INTO service_session
               (service, service_account_uuid, account_name, secret_session_key, subscriber,
                signed_in_at_ms, scrobble_from_ms, sign_in_again)
             VALUES ('lastfm', ?1, 'someone', 'KEY', 0, 1000, 2000, 1)",
            [[0x77u8; 16]],
        )
        .unwrap();

        // Seed observation_outbox rows.
        let insert_closed = |conn: &Connection, obs: Id, next_at: i64, queued_at: i64| {
            conn.execute(
                "INSERT INTO observation_outbox
                   (observation_uuid, listener_uuid, played_on_server_uuid, player_uuid,
                    track_uuid, audio_asset_uuid, copy_kind, source_item_uuid,
                    source_revision_number, started_at_ms, started_mono_ms, boot_uuid,
                    start_reason, start_position_ms, track_duration_ms, context_kind,
                    shuffle, checkpoint_position_ms, checkpoint_at_ms,
                    end_position_ms, end_reason, ended_at_ms, next_attempt_at_ms, queued_at_ms)
                 VALUES (?1, zeroblob(16), zeroblob(16), zeroblob(16), zeroblob(16),
                    zeroblob(16), 'master', zeroblob(16), 1, 1000, 0, zeroblob(16),
                    'user_pick', 0, 1000, 'manual', 0, 500, 1500,
                    500, 'finished', 1500, ?2, ?3)",
                (obs.as_bytes(), next_at, queued_at),
            )
            .unwrap();
        };
        insert_closed(&conn, due_obs, 3000, 1500);
        insert_closed(&conn, quarantined_obs, i64::MAX, 2500);
        insert_closed(&conn, lib_tagged_obs, 4000, 2600);
        insert_closed(&conn, shutdown_obs, 5000, 2700);
        conn.execute(
            "UPDATE observation_outbox SET last_error = 'legacy rejection'
             WHERE observation_uuid = ?1",
            [quarantined_obs.as_bytes()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO observation_outbox
               (observation_uuid, listener_uuid, played_on_server_uuid, player_uuid,
                track_uuid, audio_asset_uuid, copy_kind, source_item_uuid,
                source_revision_number, started_at_ms, started_mono_ms, boot_uuid,
                start_reason, start_position_ms, track_duration_ms, context_kind,
                shuffle, checkpoint_position_ms, checkpoint_at_ms)
             VALUES (?1, zeroblob(16), zeroblob(16), ?2, zeroblob(16),
                zeroblob(16), 'master', zeroblob(16), 1, 1000, 0, zeroblob(16),
                'user_pick', 0, 1000, 'manual', 0, 500, 1500)",
            (open_cleared_obs.as_bytes(), player_a.as_bytes()),
        )
        .unwrap();

        // Seed active job and command receipts.
        conn.execute(
            "INSERT INTO job (id, public_uuid, kind, params_json, state, created_at_ms)
             VALUES (42, ?1, 'scan', '{}', 'running', 1000)",
            [job_uuid.as_bytes()],
        )
        .unwrap();
        for (cmd, method, result) in [
            (job_cmd, "scan.start", job_uuid.to_string()),
            (renew_cmd, "link.renew", "true".to_owned()),
            (
                move_cmd,
                "playback.move",
                r#"{"status":"accepted"}"#.to_owned(),
            ),
            (take_cmd, "link.handoff.take", "null".to_owned()),
            (old_load_cmd, "link.handoff.load", "null".to_owned()),
            (latest_load_cmd, "link.handoff.load", "null".to_owned()),
            (plain_cmd, "queue.clear", "null".to_owned()),
        ] {
            conn.execute(
                "INSERT INTO command_receipt
                   (command_uuid, request_fingerprint, method, result_json, created_at_ms)
                 VALUES (?1, zeroblob(32), ?2, ?3, 1000)",
                (cmd.as_bytes(), method, result),
            )
            .unwrap();
        }

        // Seed legacy entity-owned KV rows AND untouched scalar settings.
        let place_json = r#"{"machine":"deadbeef","data_dir":"/invented/data"}"#;
        let move_json = r#"{"handoffId":"handoff_01","createdAtMs":1000}"#;
        let take_json = r#"{"type":"taken","snapshot":{"entries":[]}}"#;
        let scalar_settings = [
            ("library.watch", "true"),
            ("link.awake", r#"{"mode":"active","minutes":30}"#),
            (
                "backup.last",
                r#"{"path":"/srv/backups/b1","at_ms":100,"reason":"on_demand"}"#,
            ),
            ("backup.failed", r#"{"at_ms":90,"message":"disk full"}"#),
            (
                "health.dismissed",
                concat!(
                    r#"{"through_revision":5,"#,
                    r#""command":"01010101-0101-0101-0101-010101010101","commands":[]}"#
                ),
            ),
            ("sync.plan_revision_floor", "512"),
            ("sync.moving.device_a", r#"{"phase":"copying"}"#),
        ];
        for (k, v) in scalar_settings {
            conn.execute(
                "INSERT INTO server_setting (key, value_json) VALUES (?1, ?2)",
                (k, v),
            )
            .unwrap();
        }
        let legacy_kv = [
            (
                format!(
                    "outbox.library.{}",
                    ritornel_contract::hex::encode(lib_tagged_obs.as_bytes()).to_ascii_uppercase()
                ),
                format!("\"{target_lib}\""),
            ),
            (
                format!("playback.cleared.{open_cleared_obs}"),
                "true".to_owned(),
            ),
            (
                format!("handoff.shutdown.{shutdown_obs}"),
                "98765".to_owned(),
            ),
            ("lastfm.scrobbling_place".to_owned(), place_json.to_owned()),
            ("lastfm.refused_at_ms".to_owned(), "4321".to_owned()),
            (
                format!(
                    "player.{}",
                    ritornel_contract::hex::encode(peer_with_player.as_bytes())
                        .to_ascii_uppercase()
                ),
                "true".to_owned(),
            ),
            (format!("move.{move_cmd}"), move_json.to_owned()),
            (
                format!("handoff.take.{player_a}.{take_cmd}"),
                take_json.to_owned(),
            ),
            (
                format!("handoff.load.{player_a}"),
                format!("\"{latest_load_cmd}\""),
            ),
        ];
        for (k, v) in &legacy_kv {
            conn.execute(
                "INSERT INTO server_setting (key, value_json) VALUES (?1, ?2)",
                (k, v),
            )
            .unwrap();
        }

        // Run v1 -> v2 migration.
        clock.set(1_760_000_001_000);
        assert_eq!(
            run(&mut conn, &SERVER[..2], &clock).unwrap(),
            Migrated {
                applied: 1,
                version: 2,
            }
        );

        let integrity: String = conn
            .query_row("PRAGMA integrity_check", [], sql_row::scalar)
            .unwrap();
        assert_eq!(integrity, "ok");

        // Verify observation_outbox backfills.
        sql_row! {
            struct ObsMigrated {
                next_attempt_at_ms: Option<i64>,
                target_library_uuid: Option<[u8; 16]>,
                quarantined_at_ms: Option<i64>,
                handoff_mono_ms: Option<i64>,
                resume_cleared: bool,
                last_error: Option<String>,
            }
        }
        let obs = |id: Id| {
            ObsMigrated::query_one(
                &conn,
                "FROM observation_outbox WHERE observation_uuid = ?1",
                [id.as_bytes()],
            )
            .unwrap()
        };
        let r_due = obs(due_obs);
        assert_eq!(
            (
                r_due.next_attempt_at_ms,
                r_due.target_library_uuid,
                r_due.quarantined_at_ms,
                r_due.handoff_mono_ms,
                r_due.resume_cleared
            ),
            (Some(3000), None, None, None, false)
        );
        let r_quar = obs(quarantined_obs);
        assert_eq!(
            (r_quar.next_attempt_at_ms, r_quar.quarantined_at_ms),
            (Some(2500), Some(2500))
        );
        assert_eq!(r_quar.last_error.as_deref(), Some("legacy rejection"));
        assert_eq!(
            obs(lib_tagged_obs).target_library_uuid,
            Some(*target_lib.as_bytes())
        );
        assert_eq!(obs(shutdown_obs).handoff_mono_ms, Some(98765));
        assert!(obs(open_cleared_obs).resume_cleared);

        // Verify service_session backfills.
        sql_row! {
            struct ServiceMigrated {
                scrobbling_place_json: Option<String>,
                refused_at_ms: Option<i64>,
            }
        }
        let svc =
            ServiceMigrated::query_one(&conn, "FROM service_session WHERE service = 'lastfm'", [])
                .unwrap();
        assert_eq!(svc.scrobbling_place_json.as_deref(), Some(place_json));
        assert_eq!(svc.refused_at_ms, Some(4321));

        // Verify session peer_has_player backfills (active with player = 1, revoked/others = 0).
        let peer_flag = |pub_byte: u8| -> bool {
            conn.query_row(
                "SELECT peer_has_player FROM session WHERE public_uuid = ?1",
                [[pub_byte; 16]],
                sql_row::scalar,
            )
            .unwrap()
        };
        assert!(!peer_flag(0x01));
        assert!(!peer_flag(0x02));
        assert!(peer_flag(0x03));
        assert!(!peer_flag(0x04));

        // Verify command_receipt backfills.
        sql_row! {
            struct ReceiptMigrated {
                retained: bool,
                job_id: Option<i64>,
                player_uuid: Option<[u8; 16]>,
                result_json: String,
                pending_move_json: Option<String>,
            }
        }
        let rcpt = |id: Id| {
            ReceiptMigrated::query_one(
                &conn,
                "FROM command_receipt WHERE command_uuid = ?1",
                [id.as_bytes()],
            )
            .unwrap()
        };
        assert_eq!(rcpt(job_cmd).job_id, Some(42));
        assert!(!rcpt(job_cmd).retained);
        assert!(rcpt(renew_cmd).retained);
        let r_move = rcpt(move_cmd);
        assert!(r_move.retained);
        assert_eq!(r_move.pending_move_json.as_deref(), Some(move_json));
        let r_take = rcpt(take_cmd);
        assert!(r_take.retained);
        assert_eq!(r_take.player_uuid, Some(*player_a.as_bytes()));
        assert_eq!(r_take.result_json, take_json);
        assert!(!rcpt(old_load_cmd).retained);
        let r_load = rcpt(latest_load_cmd);
        assert!(r_load.retained);
        assert_eq!(r_load.player_uuid, Some(*player_a.as_bytes()));
        assert!(!rcpt(plain_cmd).retained);
        assert_eq!(rcpt(plain_cmd).job_id, None);

        // Verify server_setting keeps ONLY the preserved settings untouched.
        sql_row! {
            struct SettingRow {
                key: String,
                value_json: String,
            }
        }
        let remaining: Vec<(String, String)> =
            SettingRow::query_all(&conn, "FROM server_setting ORDER BY key", [])
                .unwrap()
                .into_iter()
                .map(|r| (r.key, r.value_json))
                .collect();
        let mut expected: Vec<(String, String)> = scalar_settings
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        expected.sort();
        assert_eq!(remaining, expected);
    }

    #[test]
    fn server_v1_to_v2_quarantines_bad_library_tag_rejects_noncanonical_load_and_keeps_unbind() {
        use crate::Id;

        let mut conn = Connection::open_in_memory().unwrap();
        let clock = FixedClock::at(1_760_000_000_000);
        run(&mut conn, &SERVER[..1], &clock).unwrap();

        // Simulate a v1 backup copy where unbind_copy ran before v2 migration.
        conn.execute(
            "INSERT INTO service_session
               (service, service_account_uuid, account_name, secret_session_key, subscriber,
                signed_in_at_ms, scrobble_from_ms, sign_in_again)
             VALUES ('lastfm', ?1, 'someone', 'KEY', 0, 1000, 2000, 0)",
            [[0x88u8; 16]],
        )
        .unwrap();
        assert!(crate::service_session::unbind_copy(&conn).unwrap());

        // Seed closed listens with unreadable outbox.library.<HEX> markers (null,
        // garbage text, and quoted unhyphenated UUID): all must be quarantined rather
        // than leaving target_library_uuid NULL and unquarantined.
        for (byte, bad_val) in [
            (0x71u8, "null"),
            (0x72u8, r#""oops""#),
            (0x73u8, r#""01010101010101010101010101010101""#),
        ] {
            let obs = Id::from_bytes([byte; 16]);
            conn.execute(
                "INSERT INTO observation_outbox (
                   observation_uuid, player_uuid, listener_uuid, played_on_server_uuid,
                   track_uuid, audio_asset_uuid, copy_kind, source_item_uuid,
                   source_revision_number, started_at_ms, started_mono_ms, boot_uuid,
                   start_reason, start_position_ms, track_duration_ms, played_ms,
                   heard_ranges_json, heard_ranges_approximate, max_position_ms, seek_count,
                   pause_count, checkpoint_position_ms, checkpoint_at_ms, ended_at_ms,
                   ended_mono_ms, end_position_ms, end_reason, context_kind, shuffle,
                   queued_at_ms, attempts, next_attempt_at_ms
                 ) VALUES (
                   ?1, ?2, ?2, ?2, ?2, ?2, 'master', ?2, 1, 100, 10, ?2, 'user_pick', 0,
                   1000, 1000, '[]', 0, 1000, 0, 0, 1000, 500, 500, 50, 1000, 'finished',
                   'album', 0, 500, 0, 500
                 )",
                (obs.as_bytes(), [0x01u8; 16]),
            )
            .unwrap();
            let hex_uuid: String = obs.as_bytes().iter().map(|b| format!("{b:02X}")).collect();
            conn.execute(
                "INSERT INTO server_setting (key, value_json) VALUES (?1, ?2)",
                (format!("outbox.library.{hex_uuid}"), bad_val),
            )
            .unwrap();
        }

        // Seed link.handoff.load receipts with non-canonical (misplaced hyphens / uppercase)
        // and corrupt markers: none may be accepted or leak retained rows with NULL player_uuid.
        let hyphen_cmd = Id::from_bytes([0xad; 16]);
        let upper_cmd = Id::from_bytes([0xab; 16]);
        let other_cmd = Id::from_bytes([0x99; 16]);
        for cmd in [hyphen_cmd, upper_cmd, other_cmd] {
            conn.execute(
                "INSERT INTO command_receipt
                   (command_uuid, request_fingerprint, method, result_json, created_at_ms)
                 VALUES (?1, zeroblob(32), 'link.handoff.load', 'null', 1000)",
                [cmd.as_bytes()],
            )
            .unwrap();
        }
        for (key, val) in [
            (
                "handoff.load.11111111-1111-1111-1111-111111111111",
                r#""----adadadadadadadadadadadadadadadad""#,
            ),
            (
                "handoff.load.22222222-2222-2222-2222-222222222222",
                r#""ABABABAB-ABAB-ABAB-ABAB-ABABABABABAB""#,
            ),
            (
                "handoff.load.33333333-3333-3333-3333-333333333333",
                r#""zzzzzzzz-zzzz-zzzz-zzzz-zzzzzzzzzzzz""#,
            ),
        ] {
            conn.execute(
                "INSERT INTO server_setting (key, value_json) VALUES (?1, ?2)",
                (key, val),
            )
            .unwrap();
        }

        run(&mut conn, &SERVER[..2], &clock).unwrap();

        let place: Option<String> = conn
            .query_row(
                "SELECT scrobbling_place_json FROM service_session WHERE service = 'lastfm'",
                [],
                sql_row::scalar,
            )
            .unwrap();
        assert_eq!(place.as_deref(), Some("null"));
        sql_row! {
            struct BadAffinityRow {
                target_library_uuid: Option<Vec<u8>>,
                quarantined_at_ms: Option<i64>,
            }
        }
        for byte in [0x71u8, 0x72, 0x73] {
            let obs = Id::from_bytes([byte; 16]);
            let row = BadAffinityRow::query_one(
                &conn,
                "FROM observation_outbox WHERE observation_uuid = ?1",
                [obs.as_bytes()],
            )
            .unwrap();
            assert_eq!(row.target_library_uuid, None);
            assert!(
                row.quarantined_at_ms.is_some(),
                "unreadable outbox.library marker must quarantine listen {byte:#x}"
            );
        }
        for cmd in [hyphen_cmd, upper_cmd, other_cmd] {
            let retained: bool = conn
                .query_row(
                    "SELECT retained FROM command_receipt WHERE command_uuid = ?1",
                    [cmd.as_bytes()],
                    sql_row::scalar,
                )
                .unwrap();
            assert!(!retained);
        }
        let left: i64 = conn
            .query_row("SELECT count(*) FROM server_setting", [], sql_row::scalar)
            .unwrap();
        assert_eq!(left, 0);
    }
    /// A library with a decision about a release, and one more row that refers to
    /// it once the tables are there.
    #[test]
    fn server_v4_preserves_open_and_undelivered_listens() {
        let mut db = Connection::open_in_memory().unwrap();
        let clock = FixedClock::at(100);
        run(&mut db, &SERVER[..3], &clock).unwrap();
        db.execute_batch(
            "INSERT INTO observation_outbox (
                observation_uuid, listener_uuid, played_on_server_uuid, player_uuid, track_uuid,
                audio_asset_uuid, copy_kind, source_item_uuid, source_revision_number,
                started_at_ms, started_mono_ms, boot_uuid, start_reason, start_position_ms,
                track_duration_ms, context_kind, shuffle, checkpoint_position_ms, checkpoint_at_ms,
                ended_at_ms, end_reason, end_position_ms, attempts,
                next_attempt_at_ms, queued_at_ms)
             SELECT randomblob(16), randomblob(16), randomblob(16), randomblob(16), randomblob(16),
                    randomblob(16), 'master', randomblob(16), 1,
                    100, 1, randomblob(16), 'user_pick', 0,
                    500, 'manual', 0, 25, 125,
                    column1, column2, column3, column4, column5, column6
             FROM (VALUES (NULL, NULL, NULL, 0, NULL, NULL), (140, 'stopped', 40, 3, 200, 140));
             CREATE TEMP TABLE prior AS SELECT * FROM observation_outbox;",
        )
        .unwrap();
        let migrated = run(&mut db, &SERVER[..4], &clock).unwrap();
        assert_eq!(migrated.applied, 1);
        let same: bool = db
            .query_row(
                "SELECT (SELECT count(*) FROM observation_outbox) = 2 AND NOT EXISTS (
                 SELECT * FROM prior EXCEPT SELECT * FROM observation_outbox
             )",
                [],
                sql_row::scalar,
            )
            .unwrap();
        assert!(same);
    }

    #[test]
    fn library_v5_keeps_old_misses_and_checks_new_ones() {
        let mut db = Connection::open_in_memory().unwrap();
        let clock = FixedClock::at(1);
        run(&mut db, &LIBRARY[..4], &clock).unwrap();
        db.execute_batch(
            "INSERT INTO entity (id, kind, public_uuid, rev)
             VALUES (1, 'release', randomblob(16), 1);
             INSERT INTO release_identification
               (release_id, outcome, reason, identifying_hash, describing_hash, policy_version,
                reader_version, decided_at_ms, rev)
             VALUES (1, 'nothing', 'lengths', zeroblob(32), zeroblob(32), '8', '1', 1, 1);",
        )
        .unwrap();
        let migrated = run(&mut db, LIBRARY, &clock).unwrap();
        assert_eq!((migrated.applied, migrated.version), (1, 5));
        let read = "SELECT near_json FROM release_identification WHERE reason = 'lengths'";
        let old: Option<String> = db.query_row(read, [], sql_row::scalar).unwrap();
        assert_eq!(old, None);
        let update = "UPDATE release_identification SET near_json = ?1";
        for bad in ["", "{", "null", "1", "[]"] {
            assert!(db.execute(update, [bad]).is_err());
        }
        let json = r#"{"delta":"Track 2 · +51 s"}"#;
        db.execute(update, [json]).unwrap();
        assert!(
            db.execute(
                "UPDATE release_identification SET outcome='tie', step='toc', tied_json='[]'",
                []
            )
            .is_err()
        );
        assert_eq!(run(&mut db, LIBRARY, &clock).unwrap().applied, 0);
        let kept: String = db.query_row(read, [], sql_row::scalar).unwrap();
        assert_eq!(kept, json);
    }

    #[test]
    fn library_v3_to_v4_keeps_its_rows_and_takes_artwork() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        let clock = FixedClock::at(1);
        run(&mut conn, &LIBRARY[..3], &clock).unwrap();
        conn.execute_batch(
            "INSERT INTO entity (id, kind, public_uuid, rev)
             VALUES (1, 'release', randomblob(16), 1);
             INSERT INTO image (id, public_uuid, content_hash, mime_type, size_bytes, rev)
             VALUES (5, randomblob(16), randomblob(32), 'image/png', 1, 1);
             INSERT INTO release_identification
               (release_id, outcome, identifying_hash, describing_hash, policy_version,
                reader_version, decided_at_ms, rev)
             VALUES (1, 'nothing', zeroblob(32), zeroblob(32), '1', '1', 1, 1);",
        )
        .unwrap();
        let migrated = run(&mut conn, &LIBRARY[..4], &clock).unwrap();
        assert_eq!((migrated.applied, migrated.version), (1, 4));
        for table in ["image", "release_identification"] {
            let kept: i64 = conn
                .query_row(
                    &format!("SELECT count(*) FROM {table}"),
                    [],
                    sql_row::scalar,
                )
                .unwrap();
            assert_eq!(kept, 1, "{table}");
        }
        let lookup = |kind: &str, entity: &str, matched: &str| {
            conn.execute_batch(&format!(
                "INSERT INTO artwork_lookup VALUES
                   ('{kind}', 'a', {entity}, 'shop', 'names', 'a', 'there', {matched}, 1, 1)"
            ))
        };
        lookup("album_cover", "1", "NULL, NULL").unwrap();
        lookup("person_portrait", "NULL", "'a', 'b'").unwrap();
        for (kind, entity, matched) in [
            ("album_cover", "NULL", "NULL, NULL"),
            ("person_portrait", "1", "NULL, NULL"),
            ("artist_header", "1", "'a', NULL"),
            ("artist_header", "1", "'', ''"),
            ("booklet", "1", "NULL, NULL"),
        ] {
            assert!(
                lookup(kind, entity, matched).is_err(),
                "{kind} {entity} {matched}"
            );
        }
        // An offer is stored exactly when it has a picture.
        let offer = |reference: &str, state: &str| {
            conn.execute_batch(&format!(
                "INSERT INTO artwork_offer
                   (subject_kind, subject_key, entity_id, source, key_kind, lookup_key, reference,
                    source_order, address, edition_unsure, cassette_only, status, image_id,
                    updated_at_ms, rev)
                 VALUES ('album_cover', 'a', 1, 'shop', 'names', 'a', '{reference}', 0, 'b', 0, 0,
                         {state}, 1, 1)"
            ))
        };
        offer("a", "'stored', 5").unwrap();
        offer("b", "'pending', NULL").unwrap();
        assert!(offer("c", "'stored', NULL").is_err());
        assert!(offer("c", "'dropped', 5").is_err());
        let set = |of: &str| {
            let set = format!("UPDATE artwork_offer SET {of} WHERE reference = 'a'");
            conn.execute_batch(&set)
        };
        // An address may be unknown, but not empty.
        set("address = NULL").unwrap();
        assert!(set("address = ''").is_err());
        // A credit may have no page to link to, but a page has a line.
        set("credit_line = 'by a'").unwrap();
        assert!(set("credit_line = NULL, credit_url = 'b'").is_err());
        // What was offered goes with its lookup.
        conn.execute_batch("DELETE FROM artwork_lookup").unwrap();
        let left = "SELECT count(*) FROM artwork_offer";
        let left: i64 = conn.query_row(left, [], sql_row::scalar).unwrap();
        assert_eq!(left, 0);
    }

    /// A release shows one picture, or none because a listener said so.
    #[test]
    fn artwork_display_takes_a_picture_or_an_override() {
        let mut conn = Connection::open_in_memory().unwrap();
        run(&mut conn, LIBRARY, &FixedClock::at(1)).unwrap();
        conn.execute_batch(
            "INSERT INTO entity (id, kind, public_uuid, rev)
             VALUES (1, 'release', randomblob(16), 1);
             INSERT INTO image (id, public_uuid, content_hash, mime_type, size_bytes, rev)
             VALUES (5, randomblob(16), randomblob(32), 'image/png', 1, 1);",
        )
        .unwrap();
        let display = |key: &str, shown: &str| {
            conn.execute_batch(&format!(
                "INSERT INTO artwork_display
                   (subject_kind, subject_key, entity_id, override_own, image_id, source,
                    reference, edition_unsure, credit_line, credit_url, shown_at_ms, rev)
                 VALUES ('album_cover', '{key}', 1, {shown}, 1, 1)"
            ))
        };
        for shown in [
            "0, 5, 'shop', 'a', 1, NULL, NULL",
            "0, 5, 'shop', 'a', 0, 'by a', NULL",
            "1, 5, 'shop', 'a', 0, 'by a', 'b'",
            "1, NULL, NULL, NULL, 0, NULL, NULL",
        ] {
            display("a", shown).unwrap();
            assert!(display("b", shown).is_err(), "a release shows one cover");
            conn.execute_batch("DELETE FROM artwork_display").unwrap();
        }
        for refused in [
            "0, NULL, NULL, NULL, 0, NULL, NULL",
            "1, NULL, 'shop', NULL, 0, NULL, NULL",
            "1, NULL, NULL, 'a', 0, NULL, NULL",
            "1, NULL, NULL, NULL, 1, NULL, NULL",
            "1, NULL, NULL, NULL, 0, 'by a', NULL",
            "0, 5, NULL, 'a', 0, NULL, NULL",
            "0, 5, 'shop', NULL, 0, NULL, NULL",
            "0, 5, 'shop', 'a', 0, NULL, 'b'",
        ] {
            assert!(display("a", refused).is_err(), "{refused}");
        }
    }
}
