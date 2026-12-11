//! The first-start comparison in docs/internals/cutover.md, "Comparing an on-demand backup".

mod library;
mod server;

use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::path::Path;

use rusqlite::Connection;

use crate::database::{self, Database, Input};
use crate::{Layout, Report, Result, Tables, manifest};

/// Verify a stopped source against a stopped, once-started on-demand restore.
pub fn on_demand(source: &Path, restored: &Path) -> Report {
    let mut report = Report::default();
    if let Err(error) = verify(source, restored, &mut report) {
        report.checks.insert(error.to_string(), false);
    }
    report
}

fn verify(source: &Path, restored: &Path, report: &mut Report) -> Result<()> {
    let manifest = manifest()?;
    let mut inputs = Vec::new();
    for (label, dir) in [("source", source), ("restored", restored)] {
        database::sidecars(dir, label, report)?;
    }
    for kind in [Database::Server, Database::Library] {
        let tables = manifest.get(kind.name()).ok_or("missing table manifest")?;
        let reference = kind.reference()?;
        let mut inspect = |label, dir| -> Result<Input> {
            let path = kind.path(dir);
            let input = Input::inspect(&path, label, false, report)
                .map_err(|e| format!("{label} {}.db: {e}", kind.name()))?;
            if input.clean {
                kind.verify_schema(&input.open()?, &reference, label, report, tables)?;
            }
            Ok(input)
        };
        inspect("source", source)?;
        inputs.push((kind, tables, inspect("restored", restored)?));
    }
    if !report.clean() {
        return Ok(());
    }

    let mut temp = tempfile::Builder::new();
    temp.prefix("ritornel-diff-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let scratch = temp.tempdir()?;
    let mut taken = None;
    for (kind, tables, after) in inputs {
        let name = kind.name();
        let actual = after.open()?;
        let mut copy = writable_copy(&kind.path(source), &kind.path(scratch.path()))?;
        if matches!(kind, Database::Library) {
            let restored_copy = writable_copy(
                &kind.path(restored),
                &scratch.path().join("restored-library.db"),
            )?;
            for (label, db) in [("source", &copy), ("restored", &restored_copy)] {
                let ok = db
                    .execute_batch("INSERT INTO search_text(search_text) VALUES('integrity-check')")
                    .is_ok();
                report
                    .checks
                    .insert(format!("{label} search_text integrity-check"), ok);
            }
        }

        // Only the private copy receives the expected changes. The restored input is immutable.
        after.attach(&copy, "restored")?;
        let tx = copy.transaction()?;
        let mut counts = BTreeMap::new();
        match kind {
            Database::Server => taken = Some(server::expect_restore(&tx, &mut counts)?),
            Database::Library => {
                library::expect_restore(&tx, taken.ok_or("missing backup time")?, &mut counts)?
            }
        }
        compare(kind, tables, &tx, &actual, &counts, report)
            .map_err(|e| format!("{name} comparison: {e}"))?;
    }
    Ok(())
}

fn writable_copy(from: &Path, to: &Path) -> Result<Connection> {
    // Keep the private file's write permission even when the input is read-only.
    io::copy(&mut File::open(from)?, &mut File::create_new(to)?)?;
    let db = Connection::open(to)?;
    db.execute_batch("PRAGMA trusted_schema=OFF")?;
    Ok(db)
}

fn compare(
    kind: Database,
    tables: &Tables,
    expected: &Connection,
    actual: &Connection,
    counts: &BTreeMap<&str, usize>,
    report: &mut Report,
) -> Result<()> {
    for (table, rule) in tables {
        if matches!(kind, Database::Server) && !rule.backup {
            continue;
        }
        let layout = Layout::new(actual, table)?;
        let key = layout
            .key
            .iter()
            .filter_map(|&i| layout.columns.get(i).map(String::as_str))
            .collect::<Vec<_>>()
            .join(", ");
        let fields = if table == "search_text" {
            "rowid, *"
        } else {
            "*"
        };
        let sql = format!("SELECT {fields} FROM main.{table} ORDER BY {key}");
        let matches = equal_rows(expected, actual, &sql)?;
        let name = format!("{}.{table}", kind.name());
        report.checks.insert(format!("{name} rows"), matches);
        if matches && let Some(&rows) = counts.get(table.as_str()).filter(|&&n| n > 0) {
            report.allowed.insert(name, rows);
        }
    }
    Ok(())
}

fn equal_rows(expected: &Connection, actual: &Connection, sql: &str) -> Result<bool> {
    let mut left = expected.prepare(sql)?;
    let mut right = actual.prepare(sql)?;
    let width = left.column_count();
    let mut left = left.query([])?;
    let mut right = right.query([])?;
    loop {
        match (left.next()?, right.next()?) {
            (None, None) => return Ok(true),
            (Some(a), Some(b)) => {
                for i in 0..width {
                    if a.get_ref(i)? != b.get_ref(i)? {
                        return Ok(false);
                    }
                }
            }
            _ => return Ok(false),
        }
    }
}
