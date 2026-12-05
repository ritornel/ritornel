//! Importing invented `v0.1` `server.db` files, built from `v0.1`'s schema,
//! and opening what comes out with `v0.2`'s store.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::type_complexity
)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use ritornel_migrate::server_db::{
    Ejection, SkipChoice, V01_MIGRATIONS, V01Server, import_satellite,
};
use ritornel_migrate::{Error, Ledger};
use ritornel_store::{Id, OsEntropy, ServerStore, SystemClock};
use rusqlite::{Connection, OptionalExtension, Row, params};
use tempfile::TempDir;

const V01_SCHEMA: &str = include_str!("fixtures/v01_server.sql");

const OWNER_PERMISSIONS: &str = concat!(
    r#"["library:read","library:write","playback:control","status:read","#,
    r#""folders:manage","server:manage","services:connect","access:manage"]"#,
);

/// An invented ID: `n`, sixteen times.
fn uuid(n: u8) -> [u8; 16] {
    [n; 16]
}

/// An invented key or hash: `n`, thirty-two times.
fn key(n: u8) -> [u8; 32] {
    [n; 32]
}

fn cache_key(c: char) -> String {
    c.to_string().repeat(64)
}

/// A satellite's `v0.1` `server.db` in a new folder: one of everything it
/// keeps, and nothing a hub's library would.
fn satellite() -> (TempDir, PathBuf, Connection) {
    let dir = tempfile::Builder::new()
        .prefix("ritornel-migrate-")
        .tempdir()
        .unwrap();
    let path = dir.path().join("v01-server.db");
    let db = Connection::open(&path).unwrap();
    // As v0.1's server kept it.
    db.pragma_update(None, "journal_mode", "WAL").unwrap();
    db.execute_batch(V01_SCHEMA).unwrap();
    for (version, (name, checksum)) in (1..).zip(V01_MIGRATIONS) {
        db.execute(
            "INSERT INTO schema_migration (version, name, checksum, applied_at_ms)
             VALUES (?1, ?2, unhex(?3), 1000)",
            params![version, name, checksum],
        )
        .unwrap();
    }
    db.execute(
        "INSERT INTO server_identity
           (id, server_id, signing_key, public_key, name, role, library_id, created_at_ms)
         VALUES (1, ?1, ?2, ?3, 'Kitchen', 'satellite', ?4, 1000)",
        params![uuid(1), key(7), key(8), uuid(2)],
    )
    .unwrap();
    db.execute_batch(
        "INSERT INTO server_setting (key, value_json) VALUES
           ('library.watch', 'true'),
           ('local_credential_session_id', '1'),
           ('handoff.load.01010101-0101-0101-0101-010101010101',
            '\"1e1e1e1e-1e1e-1e1e-1e1e-1e1e1e1e1e1e\"');",
    )
    .unwrap();
    let sessions = [
        (
            1,
            "person",
            "This Mac",
            "full",
            "owner",
            key(11),
            Some(key(12)),
            None,
            None,
        ),
        (
            2,
            "server",
            "Hub",
            "full",
            "personal",
            key(13),
            None,
            Some(uuid(3)),
            Some(key(14)),
        ),
        (
            3,
            "person",
            "Old phone",
            "limited",
            "guest",
            key(15),
            None,
            None,
            None,
        ),
    ];
    for (id, subject, label, kind, role, token, media, peer, peer_key) in sessions {
        db.execute(
            "INSERT INTO session
               (id, public_id, subject_kind, label, listener_pid, kind, token_hash,
                media_token_hash, created_at_ms, revoked_at_ms, peer_server_pid,
                peer_public_key, role, permissions_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1000, ?9, ?10, ?11, ?12, ?13)",
            params![
                id,
                uuid(10 + id),
                subject,
                label,
                uuid(6),
                kind,
                token,
                media,
                (id == 3).then_some(3000),
                peer,
                peer_key,
                role,
                if role == "owner" {
                    OWNER_PERMISSIONS
                } else {
                    "[]"
                },
            ],
        )
        .unwrap();
    }
    db.execute(
        "INSERT INTO service_session
           (service, account_pid, account_name, session_key, subscriber, signed_in_at_ms,
            scrobble_from_ms, sign_in_again)
         VALUES ('lastfm', ?1, 'listener', 'invented-session-key', 1, 2000, 2500, 0)",
        [uuid(4)],
    )
    .unwrap();
    db.execute(
        "INSERT INTO hub_link
           (id, hub_server_id, hub_public_key, hub_name, library_id, hub_epoch, routes_json,
            token, linked_at_ms)
         VALUES (1, ?1, ?2, 'Hub', ?3, 3, '[\"192.0.2.10:4747\"]', 'invented-link-token', 2000)",
        params![uuid(3), key(16), uuid(2)],
    )
    .unwrap();
    db.execute(
        "INSERT INTO root (id, name, abs_path, created_at_ms)
         VALUES (1, 'Music', '/srv/music', 1000)",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO sync_root (id, root_pid, path, created_at_ms, updated_at_ms)
         VALUES (1, ?1, '/media/player', 1100, 1200)",
        [uuid(5)],
    )
    .unwrap();
    db.execute(
        "INSERT INTO command_receipt
           (command_id, request_fingerprint, method, result_json, created_at_ms)
         VALUES (?1, x'00', 'link.handoff.load', '\"loaded\"', 1000),
                (?2, x'00', 'queue.add', '{}', 1000)",
        params![uuid(30), uuid(33)],
    )
    .unwrap();
    db.execute(
        "INSERT INTO job (id, public_id, kind, params_json, state, error_json,
                          created_by_session_id,
                          created_at_ms, finished_at_ms)
         VALUES (1, ?1, 'scan', '{}', 'succeeded', NULL, 1, 1000, 1500),
                (2, ?2, 'scan', '{}', 'failed', 'the disk is full', 1, 1600, 1700)",
        params![uuid(31), uuid(32)],
    )
    .unwrap();
    db.execute(
        "INSERT INTO job_item (job_id, item_ref, state, detail_json)
         VALUES (2, 'Artist/Album/01.flac', 'failed', '{\"why\":\"full\"}')",
        [],
    )
    .unwrap();
    // A listen waiting for its first delivery, one quarantined after three,
    // and one the satellite stopped in the middle of.
    listen(&db, 1, Some(2000));
    listen(&db, 2, Some(3000));
    listen(&db, 3, None);
    db.execute(
        "INSERT INTO outbox
           (kind, dedupe_key, attempts, next_attempt_at_ms, last_error, created_at_ms)
         VALUES ('history.ingest', ?1, 0, 2000, NULL, 2000),
                ('history.ingest', ?2, 3, 9223372036854775807, 'rejected', 3000)",
        params![uuid(51), uuid(52)],
    )
    .unwrap();
    db.execute(
        "INSERT INTO queue_entry
           (id, player_pid, public_id, appearance_pid, position, shuffle_position, context_kind,
            context_ref, added_by_session_id, failed_reason, added_at_ms)
         VALUES (1, ?1, ?2, ?3, 0, 1, 'album', ?4, 1, NULL, 1000),
                (2, ?1, ?5, ?6, 1, 0, 'album', ?4, 1, 'file_changed', 1000)",
        params![uuid(1), uuid(60), uuid(61), uuid(62), uuid(63), uuid(64)],
    )
    .unwrap();
    db.execute(
        "INSERT INTO playback_session
           (id, player_pid, queue_revision, state_revision, current_entry_id, position_ms,
            resume_listen_pid, volume, muted, shuffle, repeat, listener_pid, updated_at_ms)
         VALUES (1, ?1, 4, 9, 2, 61000, ?2, 0.5, 0, 1, 'all', ?3, 5000)",
        params![uuid(1), uuid(53), uuid(6)],
    )
    .unwrap();
    db.execute(
        "INSERT INTO transcode_entry
           (id, cache_key, codec, size_bytes, file_hash, sampled_hash, created_at_ms,
            last_used_at_ms)
         VALUES (1, ?1, 'opus', 1234, ?2, ?3, 100, 200)",
        params![cache_key('a'), key(1), key(2)],
    )
    .unwrap();
    // Hints newest last; the one for the cached file is out of date.
    db.execute(
        "INSERT INTO transcode_size_hint (id, cache_key, size_bytes)
         VALUES (1, ?1, 999), (2, ?2, 1000), (3, ?3, 500)",
        params![cache_key('b'), cache_key('a'), cache_key('c')],
    )
    .unwrap();
    db.execute(
        "INSERT INTO transcode_pin (entry_id, pin_id, boot_id, owner_kind, created_at_ms)
         VALUES (1, ?1, ?2, 'http_transfer', 300)",
        params![uuid(70), uuid(71)],
    )
    .unwrap();
    db.execute(
        "INSERT INTO sync_plan
           (target_pid, inputs_hash, library_revision, basis, fits, summary_json, made_at_ms)
         VALUES (?1, ?2, 7, 'live', 1, '{}', 4000)",
        params![uuid(80), key(80)],
    )
    .unwrap();
    db.execute(
        "INSERT INTO sync_plan_action
           (plan_id, action_pid, ordinal, kind, reason, bytes, exact, detail_json)
         VALUES (1, ?1, 0, 'copy', 'wanted', 10, 1, '{}')",
        [uuid(81)],
    )
    .unwrap();
    db.execute(
        "INSERT INTO sync_target_cache (target_pid, room_json, wanted_json, updated_at_ms)
         VALUES (?1, '{}', '[]', 4000)",
        [uuid(80)],
    )
    .unwrap();
    db.execute(
        "INSERT INTO sync_choice
           (target_pid, action_pid, sync_object_id, signature, choice, updated_at_ms)
         VALUES (?1, ?2, 9, 'size:10', 'keep_library', 4000)",
        params![uuid(80), uuid(82)],
    )
    .unwrap();
    (dir, path, db)
}

/// Stages listen `n` (ID `50 + n`) on the satellite's own player: closed at
/// `ended_at_ms`, or still open.
fn listen(db: &Connection, n: u8, ended_at_ms: Option<i64>) {
    db.execute(
        "INSERT INTO listen_staging
           (id, listen_id, queue_entry_pid, listener_pid, actor_session_id, played_on_server_pid,
            player_pid, appearance_pid, asset_pid, copy_kind, device_kind, via, source_item_pid,
            source_revision_no, started_at_utc_ms, zone_name, started_mono_ms, boot_id,
            start_reason, start_position_ms, track_duration_ms, ms_played, heard_ranges_json,
            max_position_ms, context_kind, shuffle, checkpoint_position_ms, checkpoint_at_ms,
            checkpoint_mono_ms, end_position_ms, end_reason, ended_at_utc_ms, ended_mono_ms)
         VALUES (?1, ?2, ?3, ?4, 1, ?5, ?5, ?3, ?6, 'master', 'speaker', 'app', ?7, 2, 1000,
                 'Europe/Lisbon', 10, ?8, 'user_pick', 0, 180000, 120000, '[[0,120000]]',
                 120000, 'album', 0, 120000, 1120, 130, ?9, ?10, ?11, ?12)",
        params![
            n,
            uuid(50 + n),
            uuid(60),
            uuid(6),
            uuid(1),
            uuid(90),
            uuid(91),
            uuid(92),
            ended_at_ms.map(|_| 120_000),
            ended_at_ms.map(|_| "finished"),
            ended_at_ms,
            ended_at_ms.map(|_| 130),
        ],
    )
    .unwrap();
}

/// What the import in `dir` of `source` came to.
fn import(dir: &Path, source: &Path) -> (PathBuf, Result<Ledger, Error>) {
    let destination = dir.join("server.db");
    let imported = V01Server::open(source).and_then(|v01| import_satellite(&v01, &destination));
    (destination, imported)
}

/// Imports `source`, which must succeed.
fn imported(dir: &Path, source: &Path) -> (PathBuf, Ledger) {
    let (destination, imported) = import(dir, source);
    (destination, imported.unwrap())
}

/// Imports `source`, which must be refused with nothing written, and says
/// why it was.
fn refusal(dir: &Path, source: &Path) -> String {
    let (destination, imported) = import(dir, source);
    let Err(Error::Refused(why)) = imported else {
        panic!("imported, or failed otherwise: {imported:?}");
    };
    assert!(!destination.exists());
    // The source's own WAL files may be there while the test holds it open.
    let left: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| !name.starts_with("v01-server.db"))
        .collect();
    assert!(left.is_empty(), "a refused import left {left:?} behind");
    why
}

/// Every row `sql` gives, as tuples.
fn all<T>(db: &Connection, sql: &str) -> Vec<T>
where
    T: for<'a> TryFrom<&'a Row<'a>, Error = rusqlite::Error>,
{
    let mut statement = db.prepare(sql).unwrap();
    let rows = statement.query_map([], |row| T::try_from(row)).unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

fn one<T: rusqlite::types::FromSql>(db: &Connection, sql: &str) -> T {
    db.query_row(sql, [], |row| row.get(0)).unwrap()
}

#[test]
fn store_opens_import() {
    let (dir, source, _db) = satellite();
    let (destination, _) = imported(dir.path(), &source);
    let store =
        ServerStore::open(&destination, Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap();
    assert_eq!(store.migrations_applied(), 0);
    // Startup reads every handoff marker it keeps.
    store.prune_receipts().unwrap();
    assert_eq!(
        store.local_session().unwrap(),
        Some(Id::from_bytes(uuid(11)))
    );
    store.close().unwrap();
    let db = Connection::open(&destination).unwrap();
    assert_eq!(one::<String>(&db, "PRAGMA integrity_check"), "ok");
    let dangling: Option<String> = db
        .query_row("PRAGMA foreign_key_check", [], |row| row.get(0))
        .optional()
        .unwrap();
    assert_eq!(dangling, None);
}

#[cfg(unix)]
#[test]
fn import_is_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, source, _db) = satellite();
    let (destination, _) = imported(dir.path(), &source);
    let mode = std::fs::metadata(destination).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn keeps_credentials() {
    let (dir, source, _db) = satellite();
    let (destination, _) = imported(dir.path(), &source);
    let db = Connection::open(&destination).unwrap();
    assert_eq!(
        one::<[u8; 32]>(&db, "SELECT secret_signing_key FROM server_identity"),
        key(7)
    );
    let sessions: Vec<(i64, [u8; 32], Option<[u8; 32]>, i64, Option<[u8; 16]>)> = all(
        &db,
        "SELECT id, secret_token_hash, secret_media_token_hash, is_local_owner,
                    peer_server_uuid
             FROM session ORDER BY id",
    );
    assert_eq!(
        sessions,
        [
            (1, key(11), Some(key(12)), 1, None),
            (2, key(13), None, 0, Some(uuid(3))),
            (3, key(15), None, 0, None),
        ]
    );
    assert_eq!(
        one::<String>(&db, "SELECT secret_session_key FROM service_session"),
        "invented-session-key"
    );
    let link: (String, [u8; 16], [u8; 32], String, i64) = db
        .query_row(
            "SELECT secret_token, hub_server_uuid, hub_public_key, routes_json, hub_epoch
             FROM hub_link",
            [],
            |row| row.try_into(),
        )
        .unwrap();
    assert_eq!(
        link,
        (
            "invented-link-token".to_owned(),
            uuid(3),
            key(16),
            r#"["192.0.2.10:4747"]"#.to_owned(),
            3
        )
    );
}

#[test]
fn drops_local_credential_setting() {
    let (dir, source, _db) = satellite();
    let (destination, ledger) = imported(dir.path(), &source);
    let db = Connection::open(&destination).unwrap();
    let keys: Vec<(String,)> = all(&db, "SELECT key FROM server_setting ORDER BY id");
    assert_eq!(
        keys,
        [
            ("library.watch".to_owned(),),
            ("handoff.load.01010101-0101-0101-0101-010101010101".to_owned(),)
        ]
    );
    assert_eq!(
        ledger.rows("server_setting", Some("session.is_local_owner")),
        1
    );
}

#[test]
fn keeps_undelivered_listens() {
    let (dir, source, _db) = satellite();
    let (destination, ledger) = imported(dir.path(), &source);
    let db = Connection::open(&destination).unwrap();
    let listens: Vec<(
        i64,
        [u8; 16],
        Option<i64>,
        i64,
        Option<i64>,
        Option<String>,
        Option<i64>,
    )> = all(
        &db,
        "SELECT id, listen_uuid, ended_at_ms, attempts, next_attempt_at_ms, last_error,
                    queued_at_ms
             FROM observation_outbox ORDER BY id",
    );
    assert_eq!(
        listens,
        [
            (1, uuid(51), Some(2000), 0, Some(2000), None, Some(2000)),
            (
                2,
                uuid(52),
                Some(3000),
                3,
                Some(i64::MAX),
                Some("rejected".to_owned()),
                Some(3000)
            ),
            (3, uuid(53), None, 0, None, None, None),
        ]
    );
    let heard: (String, String, String, i64, [u8; 16]) = db
        .query_row(
            "SELECT hardware_kind, via, heard_ranges_json, ms_played, queue_entry_uuid
             FROM observation_outbox WHERE id = 1",
            [],
            |row| row.try_into(),
        )
        .unwrap();
    assert_eq!(
        heard,
        (
            "speaker".to_owned(),
            "app".to_owned(),
            "[[0,120000]]".to_owned(),
            120_000,
            uuid(60)
        )
    );
    assert_eq!(ledger.rows("listen_staging", Some("observation_outbox")), 3);
    assert_eq!(ledger.rows("outbox", Some("observation_outbox")), 2);
}

#[test]
fn keeps_queue_and_playback() {
    let (dir, source, _db) = satellite();
    let (destination, _) = imported(dir.path(), &source);
    let db = Connection::open(&destination).unwrap();
    let queue: Vec<(i64, [u8; 16], [u8; 16], i64, Option<String>)> = all(
        &db,
        "SELECT id, public_uuid, appearance_uuid, shuffle_position, failed_reason
             FROM queue_entry ORDER BY position",
    );
    assert_eq!(
        queue,
        [
            (1, uuid(60), uuid(61), 1, None),
            (2, uuid(63), uuid(64), 0, Some("file_changed".to_owned())),
        ]
    );
    let playback: (i64, i64, i64, [u8; 16], f64, String) = db
        .query_row(
            "SELECT current_entry_id, position_ms, state_revision, resume_listen_uuid, volume,
                    repeat
             FROM playback_session WHERE player_uuid = ?1",
            [uuid(1)],
            |row| row.try_into(),
        )
        .unwrap();
    assert_eq!(playback, (2, 61_000, 9, uuid(53), 0.5, "all".to_owned()));
}

#[test]
fn folds_size_hints_into_transcode_entry() {
    let (dir, source, _db) = satellite();
    let (destination, ledger) = imported(dir.path(), &source);
    let db = Connection::open(&destination).unwrap();
    let entries: Vec<(i64, String, i64, i64, Option<String>, i64)> = all(
        &db,
        "SELECT id, cache_key, present, size_bytes, codec, last_used_at_ms
             FROM transcode_entry ORDER BY id",
    );
    assert_eq!(
        entries,
        [
            (1, cache_key('a'), 1, 1234, Some("opus".to_owned()), 200),
            (2, cache_key('b'), 0, 999, None, 0),
            (3, cache_key('c'), 0, 500, None, 0),
        ]
    );
    assert_eq!(
        ledger.rows("transcode_size_hint", Some("transcode_entry")),
        2
    );
    assert_eq!(ledger.rows("transcode_size_hint", None), 1);
}

#[test]
fn folds_sync_root_into_root() {
    let (dir, source, _db) = satellite();
    let (destination, _) = imported(dir.path(), &source);
    let db = Connection::open(&destination).unwrap();
    let roots: Vec<(i64, String, Option<String>, Option<[u8; 16]>, String, i64)> = all(
        &db,
        "SELECT id, kind, name, root_uuid, abs_path, updated_at_ms FROM root ORDER BY id",
    );
    assert_eq!(
        roots,
        [
            (
                1,
                "library".to_owned(),
                Some("Music".to_owned()),
                None,
                "/srv/music".to_owned(),
                1000
            ),
            (
                2,
                "sync".to_owned(),
                None,
                Some(uuid(5)),
                "/media/player".to_owned(),
                1200
            ),
        ]
    );
}

#[test]
fn keeps_ended_jobs() {
    let (dir, source, _db) = satellite();
    let (destination, _) = imported(dir.path(), &source);
    let db = Connection::open(&destination).unwrap();
    let jobs: Vec<(i64, String, Option<String>)> =
        all(&db, "SELECT id, state, error FROM job ORDER BY id");
    assert_eq!(
        jobs,
        [
            (1, "succeeded".to_owned(), None),
            (2, "failed".to_owned(), Some("the disk is full".to_owned())),
        ]
    );
    assert_eq!(
        one::<String>(&db, "SELECT item_ref FROM job_item WHERE job_id = 2"),
        "Artist/Album/01.flac"
    );
}

#[test]
fn ledger_counts_dropped_rows() {
    let (dir, source, _db) = satellite();
    let (_, ledger) = imported(dir.path(), &source);
    for (table, rows) in [
        ("schema_migration", 6),
        ("transcode_pin", 1),
        ("sync_plan", 1),
        ("sync_plan_action", 1),
        ("sync_target_cache", 1),
        ("sync_choice", 1),
        ("sync_eject_open", 0),
        ("sqlite_sequence", 1),
    ] {
        assert_eq!(ledger.rows(table, None), rows, "{table}");
    }
    assert_eq!(ledger.rows("session", Some("session")), 3);
    assert_eq!(
        ledger.rows("sync_choice", Some("library.db device_skip_choice")),
        0
    );
    assert_eq!(
        ledger.rows("sync_eject", Some("library.db sync_target.ejected_at_ms")),
        0
    );
}

#[test]
fn leaves_source_unchanged() {
    let (dir, source, db) = satellite();
    drop(db);
    let before = std::fs::read(&source).unwrap();
    imported(dir.path(), &source);
    assert_eq!(std::fs::read(&source).unwrap(), before);
    for sidecar in [
        "v01-server.db-wal",
        "v01-server.db-shm",
        "v01-server.db-journal",
    ] {
        assert!(!dir.path().join(sidecar).exists(), "{sidecar} was made");
    }
}

#[test]
fn refuses_unended_job() {
    let (dir, source, db) = satellite();
    db.execute(
        "UPDATE job SET state = 'running', finished_at_ms = NULL WHERE id = 2",
        [],
    )
    .unwrap();
    assert!(refusal(dir.path(), &source).starts_with("1 jobs have not ended"));
}

#[test]
fn refuses_unfinished_eject() {
    let (dir, source, db) = satellite();
    db.execute(
        "INSERT INTO sync_eject_open (command_id, target_pid) VALUES (?1, ?2)",
        params![uuid(30), uuid(80)],
    )
    .unwrap();
    assert!(refusal(dir.path(), &source).starts_with("1 device ejects did not finish"));
}

#[test]
fn refuses_other_schema_version() {
    let (dir, source, db) = satellite();
    db.execute("DELETE FROM schema_migration WHERE version = 6", [])
        .unwrap();
    assert!(refusal(dir.path(), &source).contains("schema version 5"));
}

#[test]
fn refuses_unpaired_listen() {
    let (dir, source, db) = satellite();
    db.execute("DELETE FROM outbox WHERE dedupe_key = ?1", [uuid(51)])
        .unwrap();
    assert!(
        refusal(dir.path(), &source).starts_with("1 closed listens and outbox rows do not pair up")
    );
}

#[test]
fn refuses_hub_skip_choice() {
    let (dir, source, db) = satellite();
    db.execute("UPDATE sync_choice SET choice = 'skip'", [])
        .unwrap();
    assert!(refusal(dir.path(), &source).contains("1 sync skip choices"));
}

#[test]
fn refuses_existing_destination() {
    let (dir, source, _db) = satellite();
    let destination = dir.path().join("server.db");
    std::fs::write(&destination, b"kept").unwrap();
    let v01 = V01Server::open(&source).unwrap();
    let Err(Error::Refused(why)) = import_satellite(&v01, &destination) else {
        panic!("imported over a file");
    };
    assert!(why.contains("already exists"));
    assert_eq!(std::fs::read(&destination).unwrap(), b"kept");
}

/// A path named as the source's journal or WAL is: SQLite would delete or
/// play in what was written there when it next opened the source.
#[test]
fn refuses_sidecar_destination() {
    let (_dir, source, db) = satellite();
    db.close().unwrap();
    let v01 = V01Server::open(&source).unwrap();
    for suffix in ["-journal", "-wal", "-shm", "-WAL"] {
        let mut destination = source.clone().into_os_string();
        destination.push(suffix);
        let destination = PathBuf::from(destination);
        let Err(Error::Refused(why)) = import_satellite(&v01, &destination) else {
            panic!("imported into {destination:?}");
        };
        assert!(why.contains("journal or WAL"), "{why}");
        assert!(!destination.exists());
    }
}

#[test]
fn refuses_changed_migration() {
    let (dir, source, db) = satellite();
    db.execute(
        "UPDATE schema_migration SET checksum = zeroblob(32) WHERE version = 3",
        [],
    )
    .unwrap();
    assert!(refusal(dir.path(), &source).contains("migrations as shipped"));
}

#[test]
fn refuses_missing_migration() {
    let (dir, source, db) = satellite();
    db.execute("DELETE FROM schema_migration WHERE version = 3", [])
        .unwrap();
    assert!(refusal(dir.path(), &source).contains("migrations as shipped"));
}

#[test]
fn refuses_dangling_reference() {
    let (dir, source, db) = satellite();
    db.execute_batch(
        "PRAGMA foreign_keys = OFF;
         UPDATE transcode_pin SET entry_id = 99;",
    )
    .unwrap();
    assert!(refusal(dir.path(), &source).contains("a row of transcode_pin refers"));
}

#[test]
fn imports_analyzed_source() {
    let (dir, source, db) = satellite();
    db.execute_batch("ANALYZE").unwrap();
    imported(dir.path(), &source);
}

#[test]
fn drops_dangling_local_credential() {
    let (dir, source, db) = satellite();
    db.execute(
        "UPDATE server_setting SET value_json = '71' WHERE key = 'local_credential_session_id'",
        [],
    )
    .unwrap();
    let (destination, ledger) = imported(dir.path(), &source);
    let db = Connection::open(&destination).unwrap();
    assert_eq!(
        one::<i64>(&db, "SELECT count(*) FROM session WHERE is_local_owner = 1"),
        0
    );
    assert_eq!(
        ledger.rows("server_setting", Some("session.is_local_owner")),
        0
    );
    assert_eq!(ledger.rows("server_setting", None), 1);
}

#[test]
fn refuses_destination_journal() {
    let (dir, source, _db) = satellite();
    let journal = dir.path().join("server.db-journal");
    std::fs::write(&journal, b"left by another database").unwrap();
    let (destination, imported) = import(dir.path(), &source);
    let Err(Error::Refused(why)) = imported else {
        panic!("imported beside a journal: {imported:?}");
    };
    assert!(why.contains("server.db-journal already exists"), "{why}");
    assert!(!destination.exists());
    assert_eq!(
        std::fs::read(&journal).unwrap(),
        b"left by another database"
    );
}

/// A cleanly stopped source on media this user cannot write to.
#[cfg(unix)]
#[test]
fn imports_read_only_source() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, source, db) = satellite();
    drop(db);
    let read_only = |mode| {
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(mode)).unwrap();
    };
    read_only(0o500);
    let out = tempfile::Builder::new()
        .prefix("ritornel-migrate-")
        .tempdir()
        .unwrap();
    let (_, imported) = import(out.path(), &source);
    read_only(0o700);
    imported.unwrap();
}

/// A copy left with its commits in the WAL and no `-shm`, in a folder no one
/// may write to: the commits are read, and nothing is made beside it.
#[cfg(unix)]
#[test]
fn imports_wal_without_writing_beside_it() {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, source, db) = satellite();
    let copy = tempfile::Builder::new()
        .prefix("ritornel-migrate-")
        .tempdir()
        .unwrap();
    for suffix in ["", "-wal"] {
        let name = format!("v01-server.db{suffix}");
        std::fs::copy(source.with_file_name(&name), copy.path().join(&name)).unwrap();
    }
    drop(db);
    let mode = |mode| {
        std::fs::set_permissions(copy.path(), std::fs::Permissions::from_mode(mode)).unwrap();
    };
    mode(0o500);
    let out = tempfile::Builder::new()
        .prefix("ritornel-migrate-")
        .tempdir()
        .unwrap();
    let (_, imported) = import(out.path(), &copy.path().join("v01-server.db"));
    mode(0o700);
    let ledger = imported.unwrap();
    assert_eq!(ledger.rows("listen_staging", Some("observation_outbox")), 3);
    let mut left: Vec<_> = std::fs::read_dir(copy.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    left.sort();
    assert_eq!(left, ["v01-server.db", "v01-server.db-wal"]);
}

/// The receipt a handoff marker names outlives startup's sweep of old
/// receipts, and the rest do not.
#[test]
fn keeps_handoff_receipt() {
    let (dir, source, _db) = satellite();
    let (destination, ledger) = imported(dir.path(), &source);
    assert_eq!(ledger.rows("command_receipt", Some("command_receipt")), 2);
    let store =
        ServerStore::open(&destination, Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap();
    store.prune_receipts().unwrap();
    store.close().unwrap();
    let db = Connection::open(&destination).unwrap();
    let kept: Vec<([u8; 16], String)> =
        all(&db, "SELECT command_uuid, method FROM command_receipt");
    assert_eq!(kept, [(uuid(30), "link.handoff.load".to_owned())]);
}

#[test]
fn refuses_unnamed_handoff() {
    let (dir, source, db) = satellite();
    db.execute(
        "UPDATE server_setting SET value_json = 'null' WHERE key GLOB 'handoff.load.*'",
        [],
    )
    .unwrap();
    assert!(refusal(dir.path(), &source).starts_with(
        "the setting handoff.load.01010101-0101-0101-0101-010101010101 names no command"
    ));
}

#[test]
fn refuses_hub() {
    let (dir, source, db) = satellite();
    db.execute("UPDATE server_identity SET role = 'hub'", [])
        .unwrap();
    assert!(refusal(dir.path(), &source).starts_with("this is a hub's server.db"));
}

#[test]
fn refuses_hub_ejection() {
    let (dir, source, db) = satellite();
    db.execute(
        "INSERT INTO sync_eject (target_pid, ejected_at_ms) VALUES (?1, 4500)",
        [uuid(80)],
    )
    .unwrap();
    assert!(refusal(dir.path(), &source).contains("1 device ejections"));
}

/// What a hub keeps for its `library.db` is counted toward it, for the
/// library import to write.
#[test]
fn import_counts_rows_for_library() {
    let (dir, source, db) = satellite();
    db.execute_batch(
        "UPDATE server_identity SET role = 'hub'; UPDATE sync_choice SET choice = 'skip';",
    )
    .unwrap();
    db.execute(
        "INSERT INTO sync_eject (target_pid, ejected_at_ms) VALUES (?1, 4500)",
        [uuid(80)],
    )
    .unwrap();
    let ledger = V01Server::open(&source)
        .unwrap()
        .import(&dir.path().join("server.db"))
        .unwrap();
    assert_eq!(
        ledger.rows("sync_choice", Some("library.db device_skip_choice")),
        1
    );
    assert_eq!(
        ledger.rows("sync_eject", Some("library.db sync_target.ejected_at_ms")),
        1
    );
}

/// SQLite finds the WAL beside the file a link leads to, and so does the
/// import.
#[cfg(unix)]
#[test]
fn reads_wal_through_link() {
    let (dir, source, _db) = satellite();
    let elsewhere = tempfile::Builder::new()
        .prefix("ritornel-migrate-")
        .tempdir()
        .unwrap();
    let link = elsewhere.path().join("server.db");
    std::os::unix::fs::symlink(&source, &link).unwrap();
    let destination = dir.path().join("server.db");
    let ledger = import_satellite(&V01Server::open(&link).unwrap(), &destination).unwrap();
    assert_eq!(ledger.rows("listen_staging", Some("observation_outbox")), 3);
}

/// A copy taken in the middle of a write, journal and all: the journal
/// would undo what the write began, and the import refuses rather than read
/// the file without it.
#[test]
fn refuses_unfinished_write() {
    let (_dir, source, db) = satellite();
    drop(db);
    let db = Connection::open(&source).unwrap();
    db.pragma_update(None, "journal_mode", "DELETE").unwrap();
    db.pragma_update(None, "cache_size", 1).unwrap();
    db.execute_batch("BEGIN; UPDATE server_identity SET name = 'Half written';")
        .unwrap();
    for n in 0..200 {
        db.execute(
            "INSERT INTO server_setting (key, value_json) VALUES (?1, ?2)",
            params![format!("filler.{n}"), format!("\"{}\"", "x".repeat(2000))],
        )
        .unwrap();
    }
    let copy = tempfile::Builder::new()
        .prefix("ritornel-migrate-")
        .tempdir()
        .unwrap();
    let copied = copy.path().join("v01-server.db");
    std::fs::copy(&source, &copied).unwrap();
    let mut journal = source.clone().into_os_string();
    journal.push("-journal");
    let mut copied_journal = copied.clone().into_os_string();
    copied_journal.push("-journal");
    std::fs::copy(&journal, &copied_journal).unwrap();
    db.execute_batch("ROLLBACK").unwrap();
    let Err(Error::Refused(why)) = V01Server::open(&copied) else {
        panic!("opened a file a write left half done");
    };
    assert!(why.contains("a write that never finished"), "{why}");
}

#[test]
fn refuses_other_file() {
    let (dir, _source, _db) = satellite();
    let other = dir.path().join("notes.txt");
    std::fs::write(
        &other,
        "not a database, but long enough to be read as one's header",
    )
    .unwrap();
    let Err(Error::Refused(why)) = V01Server::open(&other) else {
        panic!("opened a text file");
    };
    assert!(why.ends_with("this is not a SQLite database"), "{why}");
}

#[test]
fn refuses_truncated_file() {
    let (dir, source, db) = satellite();
    db.close().unwrap();
    let cut = dir.path().join("cut.db");
    std::fs::write(&cut, &std::fs::read(&source).unwrap()[..2048]).unwrap();
    let Err(Error::Refused(why)) = V01Server::open(&cut) else {
        panic!("opened a cut-off file");
    };
    assert!(why.starts_with("the database is damaged"), "{why}");
}

/// A marker that is not even UTF-8, which `v0.2` takes for damage too.
#[test]
fn refuses_garbled_handoff() {
    let (dir, source, db) = satellite();
    db.execute(
        "UPDATE server_setting SET value_json = CAST(x'ff' AS TEXT)
         WHERE key GLOB 'handoff.load.*'",
        [],
    )
    .unwrap();
    assert!(refusal(dir.path(), &source).contains("names no command"));
}

#[test]
fn reads_skip_choices() {
    let (_dir, source, db) = satellite();
    db.execute("UPDATE sync_choice SET choice = 'skip'", [])
        .unwrap();
    assert_eq!(
        V01Server::open(&source).unwrap().skip_choices().unwrap(),
        [SkipChoice {
            target_uuid: uuid(80),
            action_uuid: uuid(82),
            sync_object_id: 9,
            signature: "size:10".to_owned(),
            updated_at_ms: 4000,
        }]
    );
}

#[test]
fn reads_ejections() {
    let (_dir, source, db) = satellite();
    db.execute(
        "INSERT INTO sync_eject (target_pid, ejected_at_ms) VALUES (?1, 4500)",
        [uuid(80)],
    )
    .unwrap();
    assert_eq!(
        V01Server::open(&source).unwrap().ejections().unwrap(),
        [Ejection {
            target_uuid: uuid(80),
            ejected_at_ms: 4500,
        }]
    );
}

#[test]
fn cli_imports_satellite() {
    let (dir, source, _db) = satellite();
    let destination = dir.path().join("server.db");
    let output = Command::new(env!("CARGO_BIN_EXE_ritornel-migrate"))
        .arg("satellite")
        .arg("--dst")
        .arg(&destination)
        .arg("--src")
        .arg(&source)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "exit {:?}\nstdout:\n{stdout}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("listen_staging"), "{stdout}");
    assert!(destination.exists());
}
