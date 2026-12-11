//! The first-start comparison in docs/internals/cutover.md, "Comparing an on-demand backup".

mod library;
mod server;

use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::path::Path;

use rusqlite::Connection;

use crate::database::{self, Database, Input};
use crate::{Layout, Report, Result, manifest};

/// Verify a stopped source against a stopped, once-started on-demand restore.
pub fn on_demand(source: &Path, restored: &Path) -> Result<Report> {
    let mut report = Report::default();
    let manifest = manifest()?;
    let mut inputs = Vec::new();
    for (label, dir) in [("source", source), ("restored", restored)] {
        database::sidecars(dir, label, &mut report)?;
    }
    let mut can_compare = report.clean();
    for kind in [Database::Server, Database::Library] {
        let tables = manifest.get(kind.name()).ok_or("missing table manifest")?;
        let reference = kind.reference()?;
        let mut inspect = |label, dir| -> Result<Input> {
            let path = kind.path(dir);
            let input = Input::inspect(&path, label, false, &mut report)
                .map_err(|e| format!("{label} {}.db: {e}", kind.name()))?;
            if input.clean {
                can_compare &=
                    kind.verify(&input.open()?, &reference, label, &mut report, tables)?;
            } else {
                can_compare = false;
            }
            Ok(input)
        };
        inspect("source", source)?;
        inputs.push((kind, tables, inspect("restored", restored)?));
    }
    if !can_compare {
        return Ok(report);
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
        for (table, rule) in tables {
            if matches!(kind, Database::Server) && !rule.backup {
                continue;
            }
            let layout = Layout::new(&actual, table)?;
            let sql = layout.select(table);
            let name = format!("{}.{table}", kind.name());
            let matches =
                report.compare(name.clone(), (&tx, &sql), (&actual, &sql), &layout.key)?;
            if matches && let Some(&rows) = counts.get(table.as_str()).filter(|&&n| n > 0) {
                report.allowed.insert(name, rows);
            }
        }
    }
    Ok(report)
}

fn writable_copy(from: &Path, to: &Path) -> Result<Connection> {
    // Keep the private file's write permission even when the input is read-only.
    io::copy(&mut File::open(from)?, &mut File::create_new(to)?)?;
    let db = Connection::open(to)?;
    db.execute_batch("PRAGMA trusted_schema=OFF")?;
    Ok(db)
}
