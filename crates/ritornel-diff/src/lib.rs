//! Offline verification of migrated hubs and durable-only restores.
//!
//! Supply stopped, sidecar-free snapshots. Hub verification checks both databases together,
//! including skip choices and device ejections carried from the old server into the library.
//! Library parity reads the v0.1 rows directly. Earlier schemas are normalized in memory
//! through v0.1 migration 13. Reference queries derive entity membership from bindings and
//! pre-answer snapshots, curation decisions from answers and edits, and item facts from claims.
//! No reference query executes the importer’s schema 14–16 migrations.
//!
//! Restore applies the backup timestamp and account protections to expected durable rows.
//! Rebuilt projections use the supplied expected snapshot or, by default, the source.
//!
//! Each table report contains multiset digests and up to twenty mismatched keys. Non-integer
//! keys are fingerprinted. The verifier reads secret fields into the digest only.

mod compare;
mod coverage;
mod database;
mod library;
mod protection;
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
        let source = Input::inspect(&path(v1), "v1", false, &mut report)?;
        let target = Input::inspect(&path(v2), "v2", hub, &mut report)?;
        if !(source.clean && target.clean) {
            continue;
        }
        let mut target = target.open()?;
        let reference = db.reference()?;
        let tables = manifest.get(db.name()).ok_or("missing table manifest")?;
        db.verify(&target, &reference, "v2", &mut report, tables)?;
        let target_coverage = coverage::Coverage::start(&mut target, "main")?;
        match db {
            Database::Library => {
                let server = if hub {
                    let input =
                        Input::inspect(&Database::Server.path(v1), "v1", false, &mut report)?;
                    if !input.clean {
                        continue;
                    }
                    Some(input)
                } else {
                    None
                };
                library::compare(
                    &source,
                    server.as_ref(),
                    &target,
                    &reference,
                    tables,
                    &mut report,
                )?;
            }
            Database::Server => {
                server::compare(
                    &mut source.open()?,
                    &target,
                    &reference,
                    tables,
                    &mut report,
                )?;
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
        target_coverage.finish(
            &target,
            &format!("v2.{}", db.name()),
            &[
                ("schema_migration", "applied_at_ms"),
                ("artist_credit_name", "id"),
            ],
            &mut report,
        )?;
    }
    Ok(report)
}

/// Compare backed-up rows on both legs, then rebuilt projections against the source snapshot.
pub fn restore(source: &Path, backup: &Path, restored: &Path) -> Result<Report> {
    restore_expected(source, backup, restored, None)
}

/// Use a separate post-protection snapshot as the reference for rebuilt projections.
pub fn restore_expected(
    source: &Path,
    backup: &Path,
    restored: &Path,
    expected: Option<&Path>,
) -> Result<Report> {
    let manifest = manifest()?;
    let mut report = Report::default();
    if let Some(dir) = expected {
        database::sidecars(dir, "expected", &mut report)?;
    }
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
            let input = Input::inspect(&db.path(dir), label, label != "source", &mut report)?;
            if input.clean {
                let conn = input.open()?;
                db.verify(&conn, &reference, label, &mut report, tables)?;
                connections.push((input, conn));
            }
        }
        let [(source_input, source), (_, backup_db), (_, restored)] = connections.as_slice() else {
            continue;
        };
        let protected = protection::Protection::new(db, source_input, backup)?;
        let projected = if let Some(dir) = expected {
            let input = Input::inspect(&db.path(dir), "expected", false, &mut report)?;
            if !input.clean {
                continue;
            }
            let conn = input.open()?;
            db.verify(&conn, &reference, "expected", &mut report, tables)?;
            Some(conn)
        } else {
            None
        };
        for (table, rule) in tables {
            let mut layout = Layout::new(&reference, table)?;
            let sql = if matches!(db, Database::Library) && rule.role.starts_with("derived_") {
                library::projection(table, &mut layout, None, false)?
            } else {
                layout.select(table)
            };
            if rule.backup {
                report.compare(
                    format!("source/backup {}.{table}", db.name()),
                    (&protected.db, &protected.select(table, &layout)),
                    (backup_db, &sql),
                    &layout.key,
                )?;
                report.compare(
                    format!("backup/restored {}.{table}", db.name()),
                    (backup_db, &sql),
                    (restored, &sql),
                    &layout.key,
                )?;
            } else {
                let exists: bool = backup_db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name=?1)",
                    [table],
                    |r| r.get(0),
                )?;
                if exists {
                    let count: i64 =
                        backup_db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| {
                            r.get(0)
                        })?;
                    report
                        .checks
                        .insert(format!("backup {}.{table} empty", db.name()), count == 0);
                }
                let expected = if rule.role.starts_with("derived_") {
                    projected.as_ref().unwrap_or(source)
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
