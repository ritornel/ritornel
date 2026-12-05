//! Expected durable rows after taking a protected backup. Only settings are materialized.
//! The timestamp comes from the backup manifest, independently of the rows being checked.

use std::path::Path;

use ritornel_store::Id;
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;

use crate::database::{Database, Input};
use crate::{Layout, Result};

const GLOBAL: &str = "scrobbling.held_until_import";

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
        let db = Connection::open_in_memory()?;
        db.execute_batch("PRAGMA temp_store=MEMORY")?;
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

fn holds(db: &Connection, backup: &Path) -> Result<Option<i64>> {
    let accounts = db
        .prepare("SELECT public_id FROM service_account ORDER BY id")?
        .query_map([], |r| r.get::<_, [u8; 16]>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if accounts.is_empty() {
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
    let earlier = |key: &str, fallback: i64| -> Result<i64> {
        let json: Option<String> = db
            .query_row(
                "SELECT value_json FROM library_setting WHERE key=?1",
                [key],
                |r| r.get(0),
            )
            .optional()?;
        Ok(match json {
            Some(json) => fallback.min(serde_json::from_str::<Taken>(&json)?.taken_at_ms),
            None => fallback,
        })
    };
    let base = earlier(GLOBAL, taken)?;
    let mut earliest = base;
    let mut insert = db.prepare(
        "INSERT INTO protected_library_setting(key,value_json,rev)
        SELECT ?1,json_object('takenAtMs',?2),coalesce(max(rev),0) FROM library_revision WHERE true
        ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json,rev=excluded.rev",
    )?;
    for account in accounts {
        let key = format!("{GLOBAL}.{}", Id::from_bytes(account));
        let time = earlier(&key, base)?;
        insert.execute((&key, time))?;
        earliest = earliest.min(time);
    }
    insert.execute((GLOBAL, earliest))?;
    db.execute(
        "DELETE FROM protected_library_setting WHERE key>='scrobbling.restored.'
        AND key<'scrobbling.restored/'",
        [],
    )?;
    Ok(Some(taken))
}
