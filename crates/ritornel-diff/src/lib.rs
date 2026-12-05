//! Offline verification of migrated hubs and durable-only restores.
//!
//! Supply stopped, sidecar-free snapshots. Hub verification checks both databases together,
//! including skip choices and device ejections carried from the old server into the library.
//! Restore uses the supplied source as the expected projection snapshot. Backed-up tables
//! must agree across all three directories. Excluded caches start empty.
//!
//! Each table report contains multiset digests and up to twenty mismatched keys. Non-integer
//! keys are fingerprinted. The verifier reads secret fields into the digest only.

mod compare;
mod database;
mod library;
mod server;

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use compare::{Comparison, Layout};
use database::{Database, Input};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Deserialize)]
struct Table {
    role: String,
    backup: bool,
}

type Tables = BTreeMap<String, Table>;

fn manifest() -> Result<BTreeMap<String, Tables>> {
    let mut tables: BTreeMap<String, Tables> =
        toml::from_str(include_str!("../../../schema/tables.toml"))?;
    // The manifest classifies base tables. The FTS virtual table is rebuilt with the catalog.
    tables
        .get_mut("library")
        .ok_or("missing library manifest")?
        .insert(
            "search_text".into(),
            Table {
                role: "derived_catalog".into(),
                backup: false,
            },
        );
    Ok(tables)
}

/// Stage two currently has no approved departures from strict parity.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum Fix {}

#[derive(Debug, Default, Serialize)]
pub struct Report {
    checks: BTreeMap<String, bool>,
    comparisons: Vec<Comparison>,
    ledger: BTreeMap<String, i64>,
}

impl Report {
    pub fn clean(&self) -> bool {
        self.checks.values().all(|v| *v) && self.comparisons.iter().all(Comparison::matches)
    }

    fn count(&mut self, db: &Connection, name: &str, from: &str) -> Result<()> {
        let sql = format!("SELECT count(*) FROM {from}");
        self.ledger
            .insert(name.into(), db.query_row(&sql, [], |row| row.get(0))?);
        Ok(())
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (name, ok) in &self.checks {
            writeln!(f, "{name}: {}", if *ok { "ok" } else { "failed" })?;
        }
        for (name, count) in &self.ledger {
            writeln!(f, "{name}: {count} rows")?;
        }
        for diff in &self.comparisons {
            writeln!(f, "{diff}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Scope {
    Hub,
    Library,
    Server,
}

/// Compare both sides of a migration. A single-file library import has no server choices.
pub fn parity(scope: Scope, v1: &Path, v2: &Path, fixes: &[Fix]) -> Result<Report> {
    if let Some(fix) = fixes.first() {
        match *fix {}
    }
    let manifest = manifest()?;
    let mut report = Report::default();
    if matches!(scope, Scope::Hub) {
        database::sidecars(v1, "v1", &mut report)?;
        database::sidecars(v2, "v2", &mut report)?;
    }
    for db in [Database::Library, Database::Server] {
        let hub = matches!(scope, Scope::Hub);
        match (scope, db) {
            (Scope::Library, Database::Server) | (Scope::Server, Database::Library) => continue,
            _ => {}
        }
        let path = |dir: &Path| if hub { db.path(dir) } else { dir.into() };
        let source = Input::inspect(&path(v1), "v1", hub, &mut report)?;
        let target = Input::inspect(&path(v2), "v2", hub, &mut report)?;
        if !(source.clean && target.clean) {
            continue;
        }
        let target = target.open()?;
        let reference = db.reference()?;
        let tables = manifest.get(db.name()).ok_or("missing table manifest")?;
        db.verify(&target, &reference, "v2", &mut report, tables)?;
        match db {
            Database::Library => {
                let server = if hub {
                    let input = Input::inspect(&Database::Server.path(v1), "v1", hub, &mut report)?;
                    if !input.clean {
                        continue;
                    }
                    Some(input)
                } else {
                    None
                };
                library::compare(
                    &source.open()?,
                    server.as_ref(),
                    &target,
                    &reference,
                    tables,
                    &mut report,
                )?;
            }
            Database::Server => {
                server::compare(&source.open()?, &target, &reference, tables, &mut report)?;
            }
        }
        // The target records the time its own schema was applied.
        let sql = "SELECT version, name, checksum FROM schema_migration";
        report.compare(
            format!("{}.schema_migration", db.name()),
            (&reference, sql),
            (&target, sql),
            &[0],
        )?;
    }
    Ok(report)
}

/// Compare backed-up rows on both legs, then rebuilt projections against the source snapshot.
pub fn restore(source: &Path, backup: &Path, restored: &Path) -> Result<Report> {
    let manifest = manifest()?;
    let mut report = Report::default();
    let inputs = [
        (source, "source"),
        (backup, "backup"),
        (restored, "restored"),
    ];
    for (dir, label) in inputs {
        database::sidecars(dir, label, &mut report)?;
    }
    for db in [Database::Library, Database::Server] {
        let tables = manifest.get(db.name()).ok_or("missing table manifest")?;
        let reference = db.reference()?;
        let mut connections = Vec::new();
        for (dir, label) in inputs {
            let input = Input::inspect(&db.path(dir), label, true, &mut report)?;
            if input.clean {
                let conn = input.open()?;
                db.verify(&conn, &reference, label, &mut report, tables)?;
                connections.push(conn);
            }
        }
        let [source, backup, restored] = connections.as_slice() else {
            continue;
        };
        for (table, rule) in tables {
            let mut layout = Layout::new(&reference, table)?;
            let sql = if matches!(db, Database::Library) && rule.role.starts_with("derived_") {
                library::projection(table, &mut layout, false, false)
            } else {
                layout.select(table)
            };
            let mut compare = |leg, left, right| -> Result<()> {
                report.compare(
                    format!("{leg} {}.{table}", db.name()),
                    (left, &sql),
                    (right, &sql),
                    &layout.key,
                )
            };
            if rule.backup {
                compare("source/backup", source, backup)?;
                compare("backup/restored", backup, restored)?;
            } else {
                let exists: bool = backup.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name=?1)",
                    [table],
                    |r| r.get(0),
                )?;
                if exists {
                    let count: i64 =
                        backup.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| {
                            r.get(0)
                        })?;
                    report
                        .checks
                        .insert(format!("backup {}.{table} empty", db.name()), count == 0);
                }
                let expected = if rule.role.starts_with("derived_") {
                    source
                } else {
                    &reference
                };
                report.compare(
                    format!("expected/restored {}.{table}", db.name()),
                    (expected, &sql),
                    (restored, &sql),
                    &layout.key,
                )?;
            }
        }
    }
    Ok(report)
}
