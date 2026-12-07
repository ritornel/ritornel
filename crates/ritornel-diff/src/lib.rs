//! Offline verification of migrated hubs and durable-only restores.
//!
//! Supply stopped, sidecar-free snapshots. Parity runs in two stages around the first start of
//! the migrated hub. Stage 1, before it, compares the durable tables both databases carry,
//! including skip choices and device ejections carried from the old server into the library.
//! Library parity reads the v0.1 rows directly, at schema 13 only. Reference queries derive
//! entity membership from bindings and pre-answer snapshots, curation decisions from answers and
//! edits, and item facts from claims. Every foreign key to the catalog is compared as its public
//! UUID. Stage 2, after it, compares the v0.1 library with the projections first start rebuilt,
//! keyed by public UUID, and shares no code with the importer.
//!
//! Restore applies the backup timestamp and account protections to expected durable rows.
//! Rebuilt projections use the supplied expected snapshot or, by default, the source.
//!
//! Each table report contains multiset digests, how many keys differ and up to twenty of them.
//! Non-integer keys are fingerprinted. The verifier reads secret fields into the digest only.

mod after_start;
mod compare;
mod coverage;
mod database;
mod library;
mod protection;
mod records;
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

impl Table {
    /// Stage 1 compares what first start keeps. Item facts are derived, but the claims of a
    /// revision whose payload is empty exist nowhere else.
    fn kept(&self, name: &str) -> bool {
        self.role.starts_with("durable") || name == "source_item_facts"
    }
}

/// `checks` fail the run, and so does every mismatched comparison. A failed check that
/// compared rows keeps that comparison in `failures`; `comparisons` hold drift to sign off.
#[derive(Debug, Default, Serialize)]
pub struct Report {
    checks: BTreeMap<String, bool>,
    failures: Vec<Comparison>,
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
        for diff in self.failures.iter().chain(&self.comparisons) {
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

#[derive(Debug, Clone, Copy)]
pub enum Stage {
    /// The migrated snapshot, before the hub first starts on it.
    BeforeStart,
    /// A snapshot of the library taken after the hub's first start finished.
    AfterStart,
}

/// Compare both sides of a migration. A single-file library import has no server choices.
pub fn parity(scope: Scope, stage: Stage, v1: &Path, v2: &Path) -> Result<Report> {
    match (stage, scope) {
        (Stage::BeforeStart, _) => before_start(scope, v1, v2),
        (Stage::AfterStart, Scope::Server) => Err("stage 2 compares library.db only".into()),
        (Stage::AfterStart, Scope::Hub) => {
            let path = Database::Library.path(Path::new(""));
            after_start::compare(&v1.join(&path), &v2.join(&path))
        }
        (Stage::AfterStart, Scope::Library) => after_start::compare(v1, v2),
    }
}

fn before_start(scope: Scope, v1: &Path, v2: &Path) -> Result<Report> {
    let manifest = manifest()?;
    let mut report = Report::default();
    let hub = matches!(scope, Scope::Hub);
    let databases: &[Database] = match scope {
        Scope::Hub => {
            database::sidecars(v1, "v1", &mut report)?;
            database::sidecars(v2, "v2", &mut report)?;
            &[Database::Library, Database::Server]
        }
        Scope::Library => &[Database::Library],
        Scope::Server => &[Database::Server],
    };
    let mut inputs = Vec::new();
    for db in databases {
        let path = |dir: &Path| if hub { db.path(dir) } else { dir.into() };
        let source = Input::inspect(&path(v1), "v1", false, &mut report)?;
        let target = Input::inspect(&path(v2), "v2", true, &mut report)?;
        inputs.push((*db, source, target));
    }
    let server = inputs
        .iter()
        .find_map(|(db, source, _)| (hub && matches!(db, Database::Server)).then_some(source));
    for (db, source, target) in &inputs {
        if !(source.clean && target.clean) || server.is_some_and(|s| !s.clean) {
            continue;
        }
        let mut target = target.open()?;
        let reference = db.reference()?;
        let tables = manifest.get(db.name()).ok_or("missing table manifest")?;
        db.verify(&target, &reference, "v2", &mut report, tables)?;
        let target_coverage = coverage::Coverage::start(&mut target, "main")?;
        match db {
            Database::Library => {
                library::compare(source, server, &target, &reference, tables, &mut report)?;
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
        // Stage 2 compares what first start rebuilds.
        let rebuilt = tables
            .iter()
            .filter(|(name, table)| !table.kept(name))
            .map(|(name, _)| {
                Ok((
                    name.as_str(),
                    Layout::new(&reference, name)?.columns.join(" "),
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let discards: Vec<_> = rebuilt
            .iter()
            .map(|(table, columns)| (*table, columns.as_str()))
            .chain([
                ("schema_migration", "applied_at_ms"),
                ("listener_recording_state", "loved"),
            ])
            .collect();
        target_coverage.finish(
            &target,
            &format!("v2.{}", db.name()),
            &discards,
            &mut report,
        )?;
    }
    Ok(report)
}

/// Compare backed-up rows on both legs, then rebuilt projections against the source snapshot.
/// An optional reference supplies post-protection projections in place of the source.
pub fn restore(
    source: &Path,
    backup: &Path,
    restored: &Path,
    expected: Option<&Path>,
) -> Result<Report> {
    let manifest = manifest()?;
    let mut report = Report::default();
    let mut inputs = vec![
        (source, "source"),
        (backup, "backup"),
        (restored, "restored"),
    ];
    if let Some(dir) = expected {
        inputs.push((dir, "expected"));
    }
    for &(dir, label) in &inputs {
        database::sidecars(dir, label, &mut report)?;
    }
    for db in [Database::Library, Database::Server] {
        let tables = manifest.get(db.name()).ok_or("missing table manifest")?;
        let reference = db.reference()?;
        let mut connections = Vec::new();
        for &(dir, label) in &inputs {
            let input = Input::inspect(
                &db.path(dir),
                label,
                matches!(label, "backup" | "restored"),
                &mut report,
            )?;
            if input.clean {
                let conn = input.open()?;
                db.verify(&conn, &reference, label, &mut report, tables)?;
                connections.push((input, conn));
            }
        }
        if connections.len() != inputs.len() {
            continue;
        }
        let [
            (source_input, source),
            (_, backup_db),
            (_, restored),
            expected @ ..,
        ] = connections.as_slice()
        else {
            continue;
        };
        let protected = protection::Protection::new(db, source_input, backup)?;
        let projected = expected.first().map_or(source, |(_, db)| db);
        for (table, rule) in tables {
            let mut layout = Layout::new(&reference, table)?;
            let sql = if matches!(db, Database::Library) && rule.role.starts_with("derived_") {
                library::projection(table, &mut layout, false, false)?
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
                    projected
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
