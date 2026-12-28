//! Satellite `catalog.db` replica snapshot builder (`ATTACH` + `VACUUM INTO`).

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use rusqlite::{Connection, OpenFlags, OptionalExtension, types::Value};

use crate::sqlite::Location;
use crate::{Error, LibraryStore};

static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

struct StagedReplicaCleanup<'a>(&'a Path);

impl Drop for StagedReplicaCleanup<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0);
    }
}

/// Exact 17-table + 1-FTS5 schema for a satellite `catalog.db` replica.
pub const REPLICA_SCHEMA: &str = include_str!("../../../schema/replica.sql");

const REPLICA_TABLES: &[(&str, &str)] = &[
    (
        "library_meta",
        "id, library_uuid, hub_server_id, hub_epoch, rev, derived_schema_version, \
         normalizer_version, created_at_ms, history_input_revision, catalog_revision, \
         projected_catalog_revision, history_rebuild_pending",
    ),
    ("entity", "id, kind, public_uuid, rev"),
    ("listener", "id, public_uuid, name"),
    (
        "image",
        "id, public_uuid, content_hash, dominant_color, mime_type, width, height, size_bytes, rev",
    ),
    (
        "artist",
        "id, public_uuid, display_name, display_sort_name, match_name, filed_name, listed, rev",
    ),
    ("artist_image", "id, artist_id, kind, image_id"),
    ("artist_credit", "id, display_text, rev"),
    (
        "artist_credit_name",
        "id, artist_credit_id, position, artist_id, credited_name, join_phrase, rev",
    ),
    (
        "recording",
        "id, public_uuid, display_title, display_artist_credit_id, rev",
    ),
    (
        "release_group",
        "id, public_uuid, presentation, display_release_id, display_primary_type, \
         display_secondary_types_json, display_first_date, display_first_year, rev",
    ),
    (
        "release",
        "id, public_uuid, release_group_id, display_title, display_artist_credit_id, \
         display_date, display_year, display_image_id, tile_key, listed, filed_artist, \
         filed_title, plain_title, sort_year, added_at_ms, plays, rev",
    ),
    (
        "artist_tile_shelf",
        "artist_id, shelf, year, filed_title, tile_key, rev",
    ),
    (
        "track",
        "id, public_uuid, recording_id, release_id, display_title, display_artist_credit_id, \
         display_disc_number, display_track_number, display_duration_ms, display_added_at_ms, \
         listed, filed_title, filed_album_artist, album_year, album_title, plays, rev",
    ),
    ("entity_successor", "entity_id, kind, successor_id, rev"),
    (
        "listener_recording_state",
        "listener_id, recording_id, plays, last_played_at_ms, last_played_date_ymd, \
         rating, loved_sources, updated_at_revision, rev",
    ),
    (
        "album_play_totals",
        "listener_id, tile_key, plays, last_played_at_ms, last_played_date_ymd, \
         updated_at_revision, rev",
    ),
    (
        "artwork_display",
        "subject_kind, subject_key, entity_id, override_own, image_id, source, reference, \
         edition_unsure, credit_line, credit_url, shown_at_ms, rev",
    ),
    ("search_text", "rowid, title, artist, album"),
];

impl LibraryStore {
    /// Builds a self-contained satellite `catalog.db` replica at `to`
    /// containing the 17 `replica = true` tables and `search_text` FTS5 index,
    /// without durable-only payloads or host filesystem paths.
    pub fn export_catalog_replica(&self, to: &Path) -> Result<(), Error> {
        if to.to_str().is_none() {
            return Err(Error::Invalid(
                "a replica's path must be text that SQLite can be given",
            ));
        }
        if to.try_exists().unwrap_or(true) {
            return Err(Error::Invalid("a replica is never written over a file"));
        }
        let parent = to
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let file_name = to
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("catalog.db");
        let stage_dir = loop {
            let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = parent.join(format!(".{file_name}.{}.{seq}.stage", std::process::id()));
            match std::fs::create_dir(&dir) {
                Ok(()) => break dir,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(Error::Io(e)),
            }
        };
        let cleanup = StagedReplicaCleanup(&stage_dir);
        let staged = stage_dir.join("catalog.db");
        let staged_target = staged.to_str().ok_or(Error::Invalid(
            "a replica's path must be text that SQLite can be given",
        ))?;

        let replica = Connection::open_with_flags(
            ":memory:",
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_URI,
        )?;
        replica.pragma_update(None, "foreign_keys", false)?;
        replica.execute_batch(REPLICA_SCHEMA)?;

        match self.location() {
            Location::File(path) => {
                let source = path.to_str().ok_or(Error::Invalid(
                    "the library path must be text that SQLite can be given",
                ))?;
                let uri = crate::sqlite::read_only_uri(source);
                replica.execute("ATTACH DATABASE ?1 AS hub", [uri])?;
                let tx = replica.unchecked_transaction()?;
                ensure_replica_ready(&tx, "hub")?;
                for (table, cols) in REPLICA_TABLES {
                    let sql = format!(
                        "INSERT INTO main.\"{table}\" ({cols}) SELECT {cols} FROM hub.\"{table}\""
                    );
                    tx.execute(&sql, [])?;
                }
                tx.commit()?;
                replica.execute("DETACH DATABASE hub", [])?;
            }
            Location::Memory(_) => {
                self.read_snapshot(|src| {
                    ensure_replica_ready(src, "main")?;
                    copy_from_connection(src, &replica)
                })?;
            }
        }

        replica.pragma_update(None, "foreign_keys", true)?;
        if replica
            .query_row("PRAGMA foreign_key_check", [], |_| Ok(()))
            .optional()?
            .is_some()
        {
            return Err(Error::Corrupt("replica snapshot failed foreign key check"));
        }

        replica.execute("VACUUM INTO ?1", [staged_target])?;
        drop(replica);

        std::fs::OpenOptions::new()
            .write(true)
            .open(&staged)
            .and_then(|file| file.sync_all())
            .map_err(Error::Io)?;
        let written = Location::File(staged.clone()).open(OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let verdict: String =
            written.query_row("PRAGMA quick_check", [], crate::sql_row::scalar)?;
        drop(written);
        if verdict != "ok" {
            return Err(Error::Corrupt("the replica failed SQLite's quick check"));
        }
        std::fs::hard_link(&staged, to).map_err(Error::Io)?;
        crate::platform::sync_dir(parent)?;
        drop(cleanup);
        Ok(())
    }
}

fn ensure_replica_ready(conn: &Connection, schema: &str) -> Result<(), Error> {
    let sql = format!(
        "SELECT (history_rebuild_pending <> 0 OR derived_schema_version <> ?1)
         FROM {schema}.library_meta WHERE id = 1"
    );
    if conn.query_row(
        &sql,
        [crate::DERIVED_SCHEMA_VERSION],
        crate::sql_row::scalar,
    )? {
        return Err(Error::HistoryRebuilding);
    }
    Ok(())
}

fn copy_from_connection(src: &Connection, dst: &Connection) -> Result<(), Error> {
    let tx = dst.unchecked_transaction()?;
    for (table, cols) in REPLICA_TABLES {
        let mut sel = src.prepare(&format!("SELECT {cols} FROM main.\"{table}\""))?;
        let col_count = sel.column_count();
        let placeholders = vec!["?"; col_count].join(", ");
        let mut ins = tx.prepare(&format!(
            "INSERT INTO main.\"{table}\" ({cols}) VALUES ({placeholders})"
        ))?;
        let mut rows = sel.query([])?;
        let mut values: Vec<Value> = Vec::with_capacity(col_count);
        while let Some(row) = rows.next()? {
            values.clear();
            let mut cursor = crate::sql_row::RowCursor::new(row, col_count)?;
            for _ in 0..col_count {
                values.push(cursor.next_col::<Value>()?);
            }
            ins.execute(rusqlite::params_from_iter(&values))?;
        }
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::testing::{CountingEntropy, FixedClock};
    use crate::{InvalidationSet, Role, ServerIdentity, WriteRequest};

    #[test]
    fn replica_omits_identification_evidence() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(REPLICA_SCHEMA).unwrap();
        let absent: bool = db.query_row(
            "SELECT NOT EXISTS (SELECT 1 FROM sqlite_schema WHERE name = 'release_identification')",
            [], crate::sql_row::scalar,
        ).unwrap();
        assert!(absent);
    }

    #[test]
    fn export_catalog_replica_refuses_mid_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("library.db");
        let server = ServerIdentity {
            server_id: crate::Id::from_bytes([1; 16]),
            public_key: [0; 32],
            name: "hub".to_owned(),
            role: Role::Unassigned,
            library_id: None,
            created_at_ms: 1_000,
        };
        let req = WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        };
        let (store, _) = LibraryStore::create(
            &db_path,
            &server,
            req,
            |_| "{}".to_owned(),
            Arc::new(FixedClock::at(1_000)),
            Arc::new(CountingEntropy::default()),
        )
        .unwrap();
        store
            .start_history_rebuild(
                WriteRequest {
                    method: "history.rebuild.start",
                    command: None,
                    client: None,
                },
                None,
            )
            .unwrap();

        let out_dir = tempfile::tempdir().unwrap();
        let replica_path = out_dir.path().join("catalog.db");
        let err = store.export_catalog_replica(&replica_path).unwrap_err();
        assert!(matches!(err, Error::HistoryRebuilding), "{err:?}");
        assert!(!replica_path.exists());
        assert_eq!(std::fs::read_dir(out_dir.path()).unwrap().count(), 0);

        store
            .commit_history_projection(
                WriteRequest {
                    method: "history.rebuild.finish",
                    command: None,
                    client: None,
                },
                true,
                InvalidationSet::STATS,
                |_| Ok("{}".to_owned()),
            )
            .unwrap();
        store.export_catalog_replica(&replica_path).unwrap();
        assert!(replica_path.exists());
        assert_eq!(std::fs::read_dir(out_dir.path()).unwrap().count(), 1);
        assert!(store.export_catalog_replica(&replica_path).is_err());
        assert_eq!(std::fs::read_dir(out_dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn export_catalog_replica_refuses_unprojected_library() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("library.db");
        let server = ServerIdentity {
            server_id: crate::Id::from_bytes([1; 16]),
            public_key: [0; 32],
            name: "hub".to_owned(),
            role: Role::Unassigned,
            library_id: None,
            created_at_ms: 1_000,
        };
        let req = WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        };
        let (store, _) = LibraryStore::create(
            &db_path,
            &server,
            req,
            |_| "{}".to_owned(),
            Arc::new(FixedClock::at(1_000)),
            Arc::new(CountingEntropy::default()),
        )
        .unwrap();
        store.close().unwrap();

        let reopened = LibraryStore::open(
            &db_path,
            server.server_id,
            Arc::new(FixedClock::at(1_000)),
            Arc::new(CountingEntropy::default()),
        )
        .unwrap();
        // Derived tables of another version than this program's: opened
        // first, since a newer one is refused at open.
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE library_meta SET derived_schema_version = ?1 WHERE id = 1",
            [crate::DERIVED_SCHEMA_VERSION + 1],
        )
        .unwrap();
        drop(conn);
        let out_dir = tempfile::tempdir().unwrap();
        let replica_path = out_dir.path().join("catalog.db");
        let err = reopened.export_catalog_replica(&replica_path).unwrap_err();
        assert!(matches!(err, Error::HistoryRebuilding), "{err:?}");
        assert!(!replica_path.exists());
        assert_eq!(std::fs::read_dir(out_dir.path()).unwrap().count(), 0);

        let (mem_store, _) = LibraryStore::create_in_memory(
            &server,
            WriteRequest {
                method: "library.create",
                command: None,
                client: None,
            },
            |_| "{}".to_owned(),
            Arc::new(FixedClock::at(1_000)),
            Arc::new(CountingEntropy::default()),
        )
        .unwrap();
        mem_store.exec_for_test(
            "UPDATE library_meta SET derived_schema_version = derived_schema_version + 1
             WHERE id = 1",
        );
        let mem_replica = out_dir.path().join("mem-catalog.db");
        let mem_err = mem_store.export_catalog_replica(&mem_replica).unwrap_err();
        assert!(matches!(mem_err, Error::HistoryRebuilding), "{mem_err:?}");
        assert!(!mem_replica.exists());
        assert_eq!(std::fs::read_dir(out_dir.path()).unwrap().count(), 0);
    }

    /// A shelf's code is open: a newer server may file records on a shelf
    /// this one does not know, and both the library and its replica keep it.
    #[test]
    fn shelf_codes_are_open_but_not_negative() {
        for schema in [crate::migrate::LIBRARY[0].sql, REPLICA_SCHEMA] {
            let conn = Connection::open_in_memory().unwrap();
            conn.execute_batch(schema).unwrap();
            conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
            let shelve = |artist: i64, shelf: i64| {
                conn.execute(
                    "INSERT INTO artist_tile_shelf (artist_id, shelf, filed_title, tile_key, rev)
                     VALUES (?1, ?2, 'a', 1, 1)",
                    (artist, shelf),
                )
            };
            shelve(1, 5).unwrap();
            let err = shelve(2, -1).unwrap_err();
            assert!(err.to_string().contains("CHECK constraint"), "{err}");
        }
    }
}
