//! `server.db`, from `v0.1` (schema version 6, 25 tables) to `v0.2` (14
//! tables).
//!
//! Most tables are copied row for row under their `v0.2` column names, with
//! their row IDs, so every reference between them holds. Four are folded
//! into others: `sync_root` into `root`, `listen_staging` and its `outbox`
//! row into `observation_outbox`, `transcode_size_hint` into
//! `transcode_entry`, and the `local_credential_session_id` setting into
//! `session.is_local_owner`. A hub's sync skip choices and device ejections
//! go to its `library.db`; the rest of what `v0.1` kept here, previews and
//! pins that are made again as they are needed, is dropped.

use std::path::Path;

use ritornel_store::{Id, SystemClock, migrate};
use rusqlite::ErrorCode;
use rusqlite::types::{FromSql, Value};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, params_from_iter};

use crate::{Error, Ledger, write_new};

/// The migrations of `v0.1`'s `server.db`, as shipped: name and SHA-256.
/// Only a database that has every one, and no other, is imported.
pub const V01_MIGRATIONS: [(&str, &str); 6] = [
    (
        "0001_server",
        "dcd8fce9c43a2974357d2bcb8f016bde876f16f86ec8437e2786de62803ae0c7",
    ),
    (
        "0002_hub_link",
        "dd4608c7904bfdcf0e97bd4fef1a83f0f77051bb90189b6a7e9dccd467984cdb",
    ),
    (
        "0003_transcode_cache",
        "6d3ebee8a3899432d24eb529c7e10fa14a0945e4a3259a65d030c64443a44dab",
    ),
    (
        "0004_session_permissions",
        "932cbd123e4d7bba619aa88c22613c5d6b3170ae62fdbdafe80cf253b7efc523",
    ),
    (
        "0005_multi_player",
        "5bacdc73b7ca8be387f8004234788156fc06d54475a67debad1e3f873a14afb5",
    ),
    (
        "0006_portable_sync",
        "2bda51e08b29521a249794dc486f4e057ad7bade0b392540e16d855ee258b1d1",
    ),
];

/// Every table of a `v0.1` `server.db`, SQLite's own included, by name.
const V01_TABLES: [&str; 25] = [
    "command_receipt",
    "hub_link",
    "job",
    "job_item",
    "listen_staging",
    "outbox",
    "playback_session",
    "queue_entry",
    "root",
    "schema_migration",
    "server_identity",
    "server_setting",
    "service_session",
    "session",
    "sqlite_sequence",
    "sync_choice",
    "sync_eject",
    "sync_eject_open",
    "sync_plan",
    "sync_plan_action",
    "sync_root",
    "sync_target_cache",
    "transcode_entry",
    "transcode_pin",
    "transcode_size_hint",
];

/// Rows of a `v0.1` table copied into a `v0.2` table: `select`, run on
/// `v0.1`, gives the values of `columns`, in that order.
struct Copy {
    from: &'static str,
    into: &'static str,
    columns: &'static str,
    select: &'static str,
}

/// Every copy, in an order that puts each row after the rows it refers to.
const COPIES: &[Copy] = &[
    Copy {
        from: "server_identity",
        into: "server_identity",
        columns: "id, server_uuid, secret_signing_key, public_key, name, role, library_uuid,
                  created_at_ms",
        select: "SELECT id, server_id, signing_key, public_key, name, role, library_id,
                        created_at_ms
                 FROM server_identity ORDER BY id",
    },
    Copy {
        from: "server_setting",
        into: "server_setting",
        columns: "id, key, value_json",
        select: "SELECT id, key, value_json FROM server_setting
                 WHERE key <> 'local_credential_session_id' ORDER BY id",
    },
    Copy {
        from: "session",
        into: "session",
        columns: "id, public_uuid, actor_kind, label, is_local_owner, role, permissions_json,
                  secret_token_hash, secret_media_token_hash, listener_uuid, peer_server_uuid,
                  peer_public_key, created_at_ms, revoked_at_ms",
        select: "SELECT id, public_id, subject_kind, label,
                        id IS (SELECT CAST(value_json AS INTEGER) FROM server_setting
                               WHERE key = 'local_credential_session_id'),
                        role, permissions_json, token_hash, media_token_hash, listener_pid,
                        peer_server_pid, peer_public_key, created_at_ms, revoked_at_ms
                 FROM session ORDER BY id",
    },
    Copy {
        from: "service_session",
        into: "service_session",
        columns: "id, service, service_account_uuid, account_name, secret_session_key, subscriber,
                  signed_in_at_ms, scrobble_from_ms, sign_in_again",
        select: "SELECT id, service, account_pid, account_name, session_key, subscriber,
                        signed_in_at_ms, scrobble_from_ms, sign_in_again
                 FROM service_session ORDER BY id",
    },
    Copy {
        from: "hub_link",
        into: "hub_link",
        columns: "id, hub_server_uuid, hub_public_key, hub_name, library_uuid, hub_epoch,
                  routes_json, secret_token, linked_at_ms",
        select: "SELECT id, hub_server_id, hub_public_key, hub_name, library_id, hub_epoch,
                        routes_json, token, linked_at_ms
                 FROM hub_link ORDER BY id",
    },
    Copy {
        from: "root",
        into: "root",
        columns: "id, kind, name, abs_path, created_at_ms, updated_at_ms",
        select: "SELECT id, 'library', name, abs_path, created_at_ms, created_at_ms
                 FROM root ORDER BY id",
    },
    // Sync roots are found by their UUID and path, never their row ID, so
    // they take new ones after the library roots'.
    Copy {
        from: "sync_root",
        into: "root",
        columns: "kind, root_uuid, abs_path, created_at_ms, updated_at_ms",
        select: "SELECT 'sync', root_pid, path, created_at_ms, updated_at_ms
                 FROM sync_root ORDER BY id",
    },
    // Every receipt: `v0.2` keeps some for good, such as those of handoffs
    // under way, and expires the rest itself when it starts.
    Copy {
        from: "command_receipt",
        into: "command_receipt",
        columns: "id, command_uuid, request_fingerprint, method, result_json, created_at_ms",
        select: "SELECT id, command_id, request_fingerprint, method, result_json, created_at_ms
                 FROM command_receipt ORDER BY id",
    },
    Copy {
        from: "job",
        into: "job",
        columns: "id, public_uuid, kind, dedupe_key, target_kind, target_uuid, params_json, state,
                  claimed_boot_uuid, heartbeat_at_ms, step, checkpoint_json,
                  cancel_requested_at_ms, done, total, bytes, failed_count, skipped_count,
                  current_label, error, created_by_session_id, created_at_ms, started_at_ms,
                  finished_at_ms",
        select: "SELECT id, public_id, kind, dedupe_key, target_kind, target_pid, params_json,
                        state, claimed_boot_id, heartbeat_at_ms, step, checkpoint_json,
                        cancel_requested_at_ms, done, total, bytes, failed_count, skipped_count,
                        current_label, error_json, created_by_session_id, created_at_ms,
                        started_at_ms, finished_at_ms
                 FROM job ORDER BY id",
    },
    Copy {
        from: "job_item",
        into: "job_item",
        columns: "id, job_id, item_ref, state, detail_json",
        select: "SELECT id, job_id, item_ref, state, detail_json FROM job_item ORDER BY id",
    },
    // A closed listen waiting to be delivered carries its outbox row's
    // attempts and schedule; `V01Server::open` refused any that do not pair.
    Copy {
        from: "listen_staging",
        into: "observation_outbox",
        columns: "id, listen_uuid, queue_entry_uuid, listener_uuid, actor_session_id,
                  played_on_server_uuid, player_uuid, appearance_uuid, asset_uuid, copy_kind,
                  hardware_kind, via, source_item_uuid, source_revision_no, started_at_ms,
                  zone_name, started_mono_ms, boot_uuid, start_reason, continues_listen_uuid,
                  start_position_ms, track_duration_ms, ms_played, heard_ranges_json,
                  heard_ranges_approximate, max_position_ms, seek_count, pause_count,
                  context_kind, context_uuid, shuffle, checkpoint_position_ms, checkpoint_at_ms,
                  checkpoint_mono_ms, end_position_ms, end_reason, ended_at_ms, ended_mono_ms,
                  attempts, next_attempt_at_ms, last_error, queued_at_ms",
        select: "SELECT l.id, l.listen_id, l.queue_entry_pid, l.listener_pid, l.actor_session_id,
                        l.played_on_server_pid, l.player_pid, l.appearance_pid, l.asset_pid,
                        l.copy_kind, l.device_kind, l.via, l.source_item_pid,
                        l.source_revision_no, l.started_at_utc_ms, l.zone_name,
                        l.started_mono_ms, l.boot_id, l.start_reason, l.continues_listen_id,
                        l.start_position_ms, l.track_duration_ms, l.ms_played,
                        l.heard_ranges_json, l.heard_ranges_approximate, l.max_position_ms,
                        l.seek_count, l.pause_count, l.context_kind, l.context_ref, l.shuffle,
                        l.checkpoint_position_ms, l.checkpoint_at_ms, l.checkpoint_mono_ms,
                        l.end_position_ms, l.end_reason, l.ended_at_utc_ms, l.ended_mono_ms,
                        coalesce(o.attempts, 0), o.next_attempt_at_ms, o.last_error,
                        o.created_at_ms
                 FROM listen_staging l
                 LEFT JOIN outbox o ON o.kind = 'history.ingest' AND o.dedupe_key = l.listen_id
                 ORDER BY l.id",
    },
    Copy {
        from: "queue_entry",
        into: "queue_entry",
        columns: "id, player_uuid, public_uuid, appearance_uuid, position, shuffle_position,
                  context_kind, context_uuid, added_by_session_id, failed_reason, added_at_ms",
        select: "SELECT id, player_pid, public_id, appearance_pid, position, shuffle_position,
                        context_kind, context_ref, added_by_session_id, failed_reason,
                        added_at_ms
                 FROM queue_entry ORDER BY id",
    },
    Copy {
        from: "playback_session",
        into: "playback_session",
        columns: "id, player_uuid, queue_revision, state_revision, current_entry_id, position_ms,
                  resume_listen_uuid, volume, muted, shuffle, repeat, listener_uuid,
                  updated_at_ms",
        select: "SELECT id, player_pid, queue_revision, state_revision, current_entry_id,
                        position_ms, resume_listen_pid, volume, muted, shuffle, repeat,
                        listener_pid, updated_at_ms
                 FROM playback_session ORDER BY id",
    },
    Copy {
        from: "transcode_entry",
        into: "transcode_entry",
        columns: "id, cache_key, present, codec, size_bytes, file_hash, sampled_hash,
                  created_at_ms, last_used_at_ms",
        select: "SELECT id, cache_key, 1, codec, size_bytes, file_hash, sampled_hash,
                        created_at_ms, last_used_at_ms
                 FROM transcode_entry ORDER BY id",
    },
    // `v0.1` kept no time on a size hint, only its order, newest last. They
    // take new row IDs in that order, after the cached files', and count as
    // used at 0 so they stay older than every hint `v0.2` evicts later.
    Copy {
        from: "transcode_size_hint",
        into: "transcode_entry",
        columns: "cache_key, present, size_bytes, last_used_at_ms",
        select: "SELECT cache_key, 0, size_bytes, 0 FROM transcode_size_hint
                 WHERE cache_key NOT IN (SELECT cache_key FROM transcode_entry) ORDER BY id",
    },
];

/// Rows that are not copied row for row, counted by a query on `v0.1`: where
/// they went, or `None` where they were dropped.
const COUNTED: &[(&str, Option<&str>, &str)] = &[
    // `v0.2`'s own migrations make its ledger.
    (
        "schema_migration",
        None,
        "SELECT count(*) FROM schema_migration",
    ),
    (
        "server_setting",
        Some("session.is_local_owner"),
        "SELECT count(*) FROM server_setting
         WHERE key = 'local_credential_session_id'
           AND CAST(value_json AS INTEGER) IN (SELECT id FROM session)",
    ),
    // A pointer at no session, which `v0.1` read as no local credential.
    (
        "server_setting",
        None,
        "SELECT count(*) FROM server_setting
         WHERE key = 'local_credential_session_id'
           AND CAST(value_json AS INTEGER) NOT IN (SELECT id FROM session)",
    ),
    (
        "outbox",
        Some("observation_outbox"),
        "SELECT count(*) FROM outbox",
    ),
    // A hint for a file that is cached again: the file has the true size.
    (
        "transcode_size_hint",
        None,
        "SELECT count(*) FROM transcode_size_hint
         WHERE cache_key IN (SELECT cache_key FROM transcode_entry)",
    ),
    // Pins live in memory in `v0.2`, and none outlives the server that took it.
    ("transcode_pin", None, "SELECT count(*) FROM transcode_pin"),
    ("sync_plan", None, "SELECT count(*) FROM sync_plan"),
    (
        "sync_plan_action",
        None,
        "SELECT count(*) FROM sync_plan_action",
    ),
    (
        "sync_target_cache",
        None,
        "SELECT count(*) FROM sync_target_cache",
    ),
    (
        "sync_choice",
        Some("library.db device_skip_choice"),
        "SELECT count(*) FROM sync_choice WHERE choice = 'skip'",
    ),
    // Choices other than skipping are answered by the next sync that runs.
    (
        "sync_choice",
        None,
        "SELECT count(*) FROM sync_choice WHERE choice <> 'skip'",
    ),
    (
        "sync_eject",
        Some("library.db device.ejected_at_ms"),
        "SELECT count(*) FROM sync_eject",
    ),
    (
        "sync_eject_open",
        None,
        "SELECT count(*) FROM sync_eject_open",
    ),
    (
        "sqlite_sequence",
        None,
        "SELECT count(*) FROM sqlite_sequence",
    ),
];

/// A skip a listener chose for a sync conflict on a device: a `v0.1`
/// `sync_choice` row with `choice = 'skip'`. `v0.2` keeps it in `library.db`
/// as `device_skip_choice`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkipChoice {
    /// The device's sync target.
    pub target_uuid: [u8; 16],
    /// The sync action skipped.
    pub action_uuid: [u8; 16],
    /// The `library.db` `sync_object` the conflict was over.
    pub sync_object_id: i64,
    /// What the conflict was, so a changed one is asked again.
    pub signature: String,
    /// When it was chosen.
    pub updated_at_ms: i64,
}

/// When a device was last ejected cleanly: a `v0.1` `sync_eject` row.
/// `v0.2` keeps it in `library.db` as the device's `ejected_at_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ejection {
    /// The device's sync target.
    pub target_uuid: [u8; 16],
    /// When it was ejected.
    pub ejected_at_ms: i64,
}

/// A `v0.1` `server.db`, open read-only on one snapshot, and checked to be
/// one that can be imported whole.
#[derive(Debug)]
pub struct V01Server {
    connection: Connection,
}

impl V01Server {
    /// Opens the `v0.1` `server.db` at `path` without writing to it.
    ///
    /// It refuses a database that is damaged, does not hold every `v0.1`
    /// migration as shipped, has a job that has not ended or an eject that
    /// did not finish, or has a closed listen and its delivery that do not
    /// pair up.
    ///
    /// A server that stopped cleanly left no `-wal` or `-journal` file
    /// beside its database. Then the file is read as it is, and nothing is
    /// made beside it, so it may be on read-only media. Otherwise SQLite
    /// reads the commits in the `-wal` file as well, which takes a folder it
    /// can write to, and refuses a journal of a write that never finished.
    pub fn open(path: &Path) -> Result<Self, Error> {
        let cannot = |error: String| refused(format!("{}: {error}", path.display()));
        // SQLite looks for these beside the file a link leads to, or, on
        // some systems, beside the link.
        let real = std::fs::canonicalize(path).map_err(|error| cannot(error.to_string()))?;
        let settled = [path, real.as_path()].into_iter().all(|file| {
            ["-wal", "-journal"].into_iter().all(|suffix| {
                let mut sidecar = file.as_os_str().to_owned();
                sidecar.push(suffix);
                // Only a sidecar known to be absent lets the file be read as it is.
                matches!(Path::new(&sidecar).symlink_metadata(),
                         Err(error) if error.kind() == std::io::ErrorKind::NotFound)
            })
        });
        // SQLite reads a name that starts `file:` as a URI.
        let path = if path.is_relative() {
            Path::new(".").join(path)
        } else {
            path.to_owned()
        };
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let opened = match path.to_str() {
            Some(name) if settled => {
                Connection::open_with_flags(immutable(name), flags | OpenFlags::SQLITE_OPEN_URI)
            }
            _ => Connection::open_with_flags(&path, flags),
        };
        let connection = opened.map_err(|error| cannot(error.to_string()))?;
        // Every read sees the one snapshot the first read takes.
        connection.execute_batch("BEGIN")?;
        let source = Self { connection };
        // SQLite says these at the first read, in its own words.
        source.check().map_err(|error| match error {
            Error::Sqlite(sqlite) => match sqlite.sqlite_error_code() {
                Some(ErrorCode::NotADatabase) => cannot("this is not a SQLite database".into()),
                Some(ErrorCode::DatabaseCorrupt) => {
                    refused(format!("the database is damaged: {sqlite}"))
                }
                Some(ErrorCode::ReadOnly | ErrorCode::CannotOpen) => cannot(
                    "a write that never finished, or a WAL file SQLite cannot read here, lies \
                     beside it. Start the v0.1 server and stop it, then import again"
                        .into(),
                ),
                _ => Error::Sqlite(sqlite),
            },
            other => other,
        })?;
        Ok(source)
    }

    fn check(&self) -> Result<(), Error> {
        let integrity: String = self.scalar("PRAGMA integrity_check")?;
        if integrity != "ok" {
            return Err(refused(format!("the database is damaged: {integrity}")));
        }
        let mut statement = self
            .connection
            .prepare(
                "SELECT version, name, lower(hex(checksum)) FROM schema_migration ORDER BY version",
            )
            .map_err(|_| refused("this is not a Ritornel server.db: it has no migration ledger"))?;
        let migrations = statement
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get(1)?, row.get(2)?))
            })?
            .collect::<Result<Vec<(i64, String, String)>, _>>()?;
        let found = migrations
            .iter()
            .map(|(version, name, checksum)| (*version, name.as_str(), checksum.as_str()));
        let shipped = (1..)
            .zip(V01_MIGRATIONS)
            .map(|(version, (name, checksum))| (version, name, checksum));
        if !found.eq(shipped) {
            return Err(refused(format!(
                "this server.db is at schema version {}, and only one with v0.1's {} \
                 migrations as shipped is imported",
                migrations.last().map_or(0, |(version, ..)| *version),
                V01_MIGRATIONS.len()
            )));
        }
        if let Some(table) = self
            .connection
            .query_row("PRAGMA foreign_key_check", [], |row| {
                row.get::<_, String>(0)
            })
            .optional()?
        {
            return Err(refused(format!(
                "the database is damaged: a row of {table} refers to a row that is gone"
            )));
        }
        // SQLite's planner statistics, which ANALYZE makes, are not data.
        let mut statement = self.connection.prepare(
            "SELECT name FROM sqlite_schema
             WHERE type = 'table' AND name NOT LIKE 'sqlite\\_stat%' ESCAPE '\\'
             ORDER BY name",
        )?;
        let tables = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        if tables != V01_TABLES {
            return Err(refused(
                "this server.db does not have v0.1's tables, so it was changed after v0.1 \
                 made it",
            ));
        }
        // `v0.2` will not start with a handoff marker that names no command.
        let mut statement = self.connection.prepare(
            "SELECT key, value_json FROM server_setting
             WHERE key GLOB 'handoff.load.*'",
        )?;
        let mut markers = statement.query([])?;
        while let Some(row) = markers.next()? {
            let key: String = row.get(0)?;
            let Ok(json) = row.get_ref(1)?.as_str() else {
                return Err(unnamed(&key));
            };
            if serde_json::from_str::<String>(json)
                .ok()
                .and_then(|id| id.parse::<Id>().ok())
                .is_none()
            {
                return Err(unnamed(&key));
            }
        }
        let unended: i64 = self.scalar(
            "SELECT count(*) FROM job WHERE state IN ('queued', 'running', 'cancelling')",
        )?;
        if unended > 0 {
            return Err(refused(format!(
                "{unended} jobs have not ended. Start the v0.1 server and let them finish or \
                 cancel them, then stop it and import again"
            )));
        }
        let ejecting: i64 = self.scalar("SELECT count(*) FROM sync_eject_open")?;
        if ejecting > 0 {
            return Err(refused(format!(
                "{ejecting} device ejects did not finish. Start the v0.1 server, eject the \
                 device again, then stop it and import again"
            )));
        }
        let unpaired: i64 = self.scalar(
            "SELECT (SELECT count(*) FROM outbox o
                     WHERE o.kind <> 'history.ingest'
                        OR NOT EXISTS (SELECT 1 FROM listen_staging l
                                       WHERE l.listen_id = o.dedupe_key
                                         AND l.ended_at_utc_ms IS NOT NULL))
                  + (SELECT count(*) FROM listen_staging l
                     WHERE l.ended_at_utc_ms IS NOT NULL
                       AND NOT EXISTS (SELECT 1 FROM outbox o
                                       WHERE o.kind = 'history.ingest'
                                         AND o.dedupe_key = l.listen_id))",
        )?;
        if unpaired > 0 {
            return Err(refused(format!(
                "{unpaired} closed listens and outbox rows do not pair up, so they cannot be \
                 carried over whole. `ritornel-server outbox list` under v0.1 shows what waits"
            )));
        }
        Ok(())
    }

    /// The sync skip choices, for a hub's `library.db` import.
    pub fn skip_choices(&self) -> Result<Vec<SkipChoice>, Error> {
        let mut statement = self.connection.prepare(
            "SELECT target_pid, action_pid, sync_object_id, signature, updated_at_ms
             FROM sync_choice WHERE choice = 'skip' ORDER BY target_pid, action_pid",
        )?;
        let choices = statement
            .query_map([], |row| {
                Ok(SkipChoice {
                    target_uuid: row.get(0)?,
                    action_uuid: row.get(1)?,
                    sync_object_id: row.get(2)?,
                    signature: row.get(3)?,
                    updated_at_ms: row.get(4)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(choices)
    }

    /// When each device was last ejected cleanly, for a hub's `library.db`
    /// import.
    pub fn ejections(&self) -> Result<Vec<Ejection>, Error> {
        let mut statement = self
            .connection
            .prepare("SELECT target_pid, ejected_at_ms FROM sync_eject ORDER BY target_pid")?;
        let ejections = statement
            .query_map([], |row| {
                Ok(Ejection {
                    target_uuid: row.get(0)?,
                    ejected_at_ms: row.get(1)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(ejections)
    }

    /// Writes `v0.2`'s `server.db` at `destination` with [`write_new`], and
    /// says where every row went.
    ///
    /// The skip choices and ejections that go to `library.db` are only
    /// counted: the hub's `library.db` import writes them, from
    /// [`skip_choices`](Self::skip_choices) and [`ejections`](Self::ejections).
    /// It fails, writing nothing, if any row of `v0.1` is not accounted for.
    pub fn import(&self, destination: &Path) -> Result<Ledger, Error> {
        write_new(destination, |connection| {
            migrate::run(connection, migrate::SERVER, &SystemClock)?;
            connection.pragma_update(None, "foreign_keys", true)?;
            let transaction = connection.transaction()?;
            let mut ledger = Ledger::default();
            for copy in COPIES {
                ledger.push(copy.from, self.copy(&transaction, copy)?, Some(copy.into));
            }
            for &(from, into, count) in COUNTED {
                ledger.push(from, self.scalar(count)?, into);
            }
            for table in V01_TABLES {
                let rows: i64 = self.scalar(&format!("SELECT count(*) FROM {table}"))?;
                let accounted: i64 = ledger
                    .lines
                    .iter()
                    .filter(|line| line.from == table)
                    .map(|line| line.rows)
                    .sum();
                if rows != accounted {
                    return Err(refused(format!(
                        "{table} has {rows} rows, and {accounted} were accounted for"
                    )));
                }
            }
            transaction.commit()?;
            Ok(ledger)
        })
    }

    fn copy(&self, transaction: &Transaction<'_>, copy: &Copy) -> Result<i64, Error> {
        let failed = |source| Error::Copy {
            from: copy.from,
            into: copy.into,
            source,
        };
        let mut read = self.connection.prepare(copy.select)?;
        let columns = read.column_count();
        let insert = format!(
            "INSERT INTO {} ({}) VALUES ({})",
            copy.into,
            copy.columns,
            vec!["?"; columns].join(", ")
        );
        let mut write = transaction.prepare(&insert).map_err(failed)?;
        let mut rows = read.query([])?;
        let mut copied = 0;
        while let Some(row) = rows.next()? {
            let values = (0..columns)
                .map(|column| row.get::<_, Value>(column))
                .collect::<Result<Vec<_>, _>>()?;
            write.execute(params_from_iter(values)).map_err(failed)?;
            copied += 1;
        }
        Ok(copied)
    }

    fn scalar<T: FromSql>(&self, sql: &str) -> Result<T, Error> {
        Ok(self.connection.query_row(sql, [], |row| row.get(0))?)
    }
}

/// Imports a satellite's `v0.1` `server.db` into a new `v0.2` one at
/// `destination`.
///
/// A satellite has no `library.db`, so it refuses a hub's `server.db`, and
/// one holding sync skip choices or device ejections, which only a hub's
/// library keeps.
pub fn import_satellite(source: &V01Server, destination: &Path) -> Result<Ledger, Error> {
    let role: Option<String> = source
        .connection
        .query_row("SELECT role FROM server_identity", [], |row| row.get(0))
        .optional()?;
    if role.as_deref() == Some("hub") {
        return Err(refused(
            "this is a hub's server.db: import it with the hub's library.db",
        ));
    }
    let skips: i64 = source.scalar("SELECT count(*) FROM sync_choice WHERE choice = 'skip'")?;
    let ejections: i64 = source.scalar("SELECT count(*) FROM sync_eject")?;
    if skips + ejections > 0 {
        return Err(refused(format!(
            "this server.db holds {skips} sync skip choices and {ejections} device ejections, \
             which belong in a hub's library.db, so it is a hub's: import it with the hub's \
             library.db"
        )));
    }
    source.import(destination)
}

/// The SQLite URI that opens the file at `path` as immutable: read as it is,
/// with no lock taken and no file made beside it.
fn immutable(path: &str) -> String {
    // An absolute path takes an empty authority, so one that starts `//`
    // is not read as a host.
    let mut uri = String::from(if path.starts_with('/') {
        "file://"
    } else {
        "file:"
    });
    for c in path.chars() {
        match c {
            '%' => uri.push_str("%25"),
            '?' => uri.push_str("%3f"),
            '#' => uri.push_str("%23"),
            c => uri.push(c),
        }
    }
    uri.push_str("?immutable=1");
    uri
}

fn unnamed(key: &str) -> Error {
    refused(format!(
        "the setting {key} names no command, and v0.2 does not start with it: the database is \
         damaged"
    ))
}

fn refused(why: impl Into<String>) -> Error {
    Error::Refused(why.into())
}
