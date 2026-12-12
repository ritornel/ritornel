//! Expected durable rows after taking a protected backup. Only settings are materialized.
//! The timestamp comes from the backup manifest, independently of the rows being checked.

use std::path::Path;

use ritornel_store::Id;
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;

use crate::database::{Database, Input};
use crate::{Layout, Result};

const HELD: &str = "scrobbling.held_until_import";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Taken {
    taken_at_ms: i64,
}

pub(super) struct Protection {
    pub(super) db: Connection,
    taken: Option<i64>,
}

impl Protection {
    pub(super) fn new(kind: Database, source: &Input, backup: &Path) -> Result<Self> {
        let db = crate::database::scratch()?;
        source.attach(&db, "source")?;
        let taken = match kind {
            Database::Library => holds(&db, backup)?,
            Database::Server => {
                db.execute_batch(
                    "CREATE TEMP TABLE protected_server_setting (
                    id INTEGER PRIMARY KEY, key TEXT UNIQUE, value_json TEXT);
                    INSERT INTO protected_server_setting
                    SELECT id,key,value_json FROM server_setting;
                    INSERT INTO protected_server_setting(key,value_json)
                    SELECT service || '.scrobbling_place','null' FROM service_session
                    WHERE scrobble_from_ms IS NOT NULL
                    ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json;",
                )?;
                None
            }
        };
        db.execute_batch("PRAGMA query_only=ON")?;
        Ok(Self { db, taken })
    }

    pub(super) fn select(&self, table: &str, layout: &Layout) -> String {
        if table == "server_setting" || (table == "library_setting" && self.taken.is_some()) {
            return layout.select(&format!("protected_{table}"));
        }
        let columns = layout
            .columns
            .iter()
            .map(|column| self.column(table, column))
            .collect::<Vec<_>>();
        format!("SELECT {} FROM {table}", columns.join(", "))
    }

    fn column(&self, table: &str, column: &str) -> String {
        if table == "service_session" && column == "scrobble_from_ms" {
            return "NULL".into();
        }
        let Some(taken) = self.taken.filter(|_| table == "history_delivery") else {
            return column.into();
        };
        let after = match column {
            "detail" => "'the library was restored before it was sent again'".into(),
            "next_attempt_at_ms" => "NULL".into(),
            "updated_at_ms" => taken.to_string(),
            "rev" => "(SELECT coalesce(max(rev),0) FROM library_revision)".into(),
            _ => return column.into(),
        };
        format!(
            "iif(state='unknown' AND detail=
            'an import found that the service does not have it', {after},{column})"
        )
    }
}

pub(super) fn hold_keys(db: &Connection) -> Result<Vec<String>> {
    let mut accounts = db.prepare("SELECT public_uuid FROM service_account ORDER BY id")?;
    let keys = accounts.query_map([], |r| {
        let account = Id::from_bytes(r.get(0)?);
        Ok(format!("{HELD}.{account}"))
    })?;
    Ok(keys.collect::<rusqlite::Result<_>>()?)
}

pub(super) fn hold_boundary(
    db: &Connection,
    key: &str,
    taken: i64,
    backup_rev: i64,
) -> Result<(i64, i64)> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Prior {
        first_revision: Option<i64>,
        taken_at_ms: i64,
    }
    let prior: Option<(String, i64)> = db
        .query_row(
            "SELECT value_json,rev FROM library_setting WHERE key=?1",
            [key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((json, rev)) = prior else {
        return Ok((backup_rev, taken));
    };
    let hold: Prior =
        serde_json::from_str(&json).map_err(|_| "library.library_setting: invalid source hold")?;
    Ok((
        hold.first_revision.unwrap_or(rev),
        taken.min(hold.taken_at_ms),
    ))
}

fn holds(db: &Connection, backup: &Path) -> Result<Option<i64>> {
    let keys = hold_keys(db)?;
    if keys.is_empty() {
        return Ok(None);
    }
    let manifest = std::fs::File::open(backup.join("backup.json"))
        .map_err(|e| format!("reading backup.json for the hold timestamp: {e}"))?;
    let taken = serde_json::from_reader::<_, Taken>(manifest)?.taken_at_ms;
    db.execute_batch(
        "CREATE TEMP TABLE protected_library_setting(
        id INTEGER PRIMARY KEY,key TEXT UNIQUE,value_json TEXT,rev INTEGER);
        INSERT INTO protected_library_setting SELECT id,key,value_json,rev FROM library_setting;",
    )?;
    let rev: i64 = db.query_row(
        "SELECT coalesce(max(rev),0) FROM library_revision",
        [],
        |r| r.get(0),
    )?;
    let mut insert = db.prepare(
        "INSERT INTO protected_library_setting(key,value_json,rev)
        VALUES(?1,json_object('firstRevision',?2,'takenAtMs',?3),?4)
        ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json,rev=excluded.rev",
    )?;
    for key in keys {
        let (first, earlier) = hold_boundary(db, &key, taken, rev)?;
        insert.execute((key, first, earlier, rev))?;
    }
    db.execute(
        "DELETE FROM protected_library_setting WHERE key>='scrobbling.restored.'
        AND key<'scrobbling.restored/'",
        [],
    )?;
    Ok(Some(taken))
}
