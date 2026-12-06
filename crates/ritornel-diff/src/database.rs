use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use ritornel_store::{SystemClock, migrate};
use rusqlite::{Connection, OpenFlags};
use url::Url;

use crate::{Report, Result};

pub(super) fn scratch() -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_URI;
    let db = Connection::open_in_memory_with_flags(flags)?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY")?;
    crate::library::register_comparison_functions(&db)?;
    Ok(db)
}

type SchemaObject = (String, String, String, Option<String>);

pub(crate) struct Input {
    uri: Url,
    pub(crate) clean: bool,
}

impl Input {
    pub(crate) fn inspect(
        path: &Path,
        label: &str,
        check_mode: bool,
        report: &mut Report,
    ) -> Result<Self> {
        let canonical = path.canonicalize()?;
        let mut uri = Url::from_file_path(&canonical).map_err(|_| "invalid database path")?;
        uri.set_query(Some("mode=ro&immutable=1"));
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let mut clean = true;
        // Immutable reads bypass WAL recovery. Refuse even a dangling sidecar first.
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut absent = true;
            for file in [path, &canonical] {
                let mut sidecar = file.as_os_str().to_owned();
                sidecar.push(suffix);
                match fs::symlink_metadata(sidecar) {
                    Ok(_) => absent = false,
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
            report
                .checks
                .insert(format!("{label} {name}{suffix} absent"), absent);
            clean &= absent;
        }
        #[cfg(not(unix))]
        let _ = check_mode;
        #[cfg(unix)]
        if check_mode {
            use std::os::unix::fs::PermissionsExt;
            let ok = fs::metadata(&canonical)?.permissions().mode() & 0o7777 == 0o600;
            report
                .checks
                .insert(format!("{label} {name} mode 0600"), ok);
        }
        Ok(Self { uri, clean })
    }

    pub(crate) fn open(&self) -> Result<Connection> {
        let db = Connection::open_with_flags(
            self.uri.as_str(),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )?;
        db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")?;
        crate::library::register_comparison_functions(&db)?;
        ritornel_store::cold::register(&db)?;
        Ok(db)
    }

    pub(crate) fn attach(&self, scratch: &Connection, schema: &str) -> Result<()> {
        scratch.execute("ATTACH ?1 AS ?2", [self.uri.as_str(), schema])?;
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Database {
    Library,
    Server,
}

impl Database {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Library => "library",
            Self::Server => "server",
        }
    }

    pub(crate) fn path(self, dir: &Path) -> PathBuf {
        dir.join(format!("{}.db", self.name()))
    }

    pub(crate) fn reference(self) -> Result<Connection> {
        let mut db = Connection::open_in_memory()?;
        let migrations = match self {
            Self::Library => migrate::LIBRARY,
            Self::Server => migrate::SERVER,
        };
        migrate::run(&mut db, migrations, &SystemClock)?;
        Ok(db)
    }

    pub(crate) fn verify(
        self,
        db: &Connection,
        reference: &Connection,
        label: &str,
        report: &mut Report,
        tables: &crate::Tables,
    ) -> Result<()> {
        let objects = |db: &Connection| -> rusqlite::Result<BTreeSet<SchemaObject>> {
            db.prepare(
                "SELECT type,name,tbl_name,sql FROM sqlite_schema
                WHERE name NOT GLOB 'sqlite_autoindex_*' AND name <> 'sqlite_sequence'
                AND name NOT GLOB 'sqlite_stat*'",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect()
        };
        let actual = objects(db)?;
        let mut expected = objects(reference)?;
        if label == "backup" {
            let present: BTreeSet<_> = actual
                .iter()
                .filter(|o| o.0 == "table" || o.0 == "view")
                .map(|o| o.1.as_str())
                .collect();
            expected.retain(|(_, _, owner, _)| {
                let owner = if owner.starts_with("search_text_") {
                    "search_text"
                } else {
                    owner
                };
                present.contains(owner) || tables.get(owner).is_some_and(|t| t.backup)
            });
        }
        for (kind, name, _, _) in expected.symmetric_difference(&actual) {
            report.checks.insert(
                format!("{label} {} {kind} {name} schema", self.name()),
                false,
            );
        }
        report.checks.insert(
            format!("{label} {} schema", self.name()),
            actual == expected,
        );
        // Every application table in the current reference must have a comparison rule.
        let names: BTreeSet<String> = reference
            .prepare(
                "SELECT name FROM pragma_table_list
            WHERE schema='main' AND type IN ('table','virtual') AND name NOT GLOB 'sqlite_*'",
            )?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        report.checks.insert(
            format!("{} manifest coverage", self.name()),
            names.iter().eq(tables.keys()),
        );
        let prefix = format!("{label} {}", self.name());
        if matches!(self, Self::Library) {
            let has_track = actual.iter().any(|o| o.0 == "table" && o.1 == "track");
            for (name, sql) in [
                (
                    "MTP keys assigned or NULL",
                    "SELECT NOT EXISTS (SELECT 1 FROM sync_action a JOIN device_identity i
                     ON i.device_id=a.device_id
                     WHERE i.transport='mtp' AND a.object_key LIKE 'pending:%')",
                ),
                (
                    "placements sharing track_id agree on release_id",
                    "SELECT NOT EXISTS (
                        SELECT 1 FROM placement WHERE track_id IS NOT NULL
                        GROUP BY track_id
                        HAVING count(DISTINCT release_id) > 1
                            OR (count(release_id) > 0 AND count(release_id) < count(*))
                    )",
                ),
                (
                    "placements sharing release_id agree on release_group_id",
                    "SELECT NOT EXISTS (
                        SELECT 1 FROM placement WHERE release_id IS NOT NULL
                        GROUP BY release_id
                        HAVING count(DISTINCT release_group_id) > 1
                            OR count(release_group_id) < count(*)
                    )",
                ),
            ]
            .into_iter()
            .chain(has_track.then_some((
                "placements with track_id agree with track.release_id",
                "SELECT NOT EXISTS (
                    SELECT 1 FROM placement p JOIN track t ON t.id = p.track_id
                    WHERE p.release_id IS NOT t.release_id
                )",
            ))) {
                let ok: bool = db.query_row(sql, [], |r| r.get(0))?;
                report.checks.insert(format!("{prefix} {name}"), ok);
            }
        }
        let ok: bool = db.query_row("PRAGMA integrity_check", [], |r| {
            Ok(r.get::<_, String>(0)? == "ok")
        })?;
        report
            .checks
            .insert(format!("{prefix} integrity_check"), ok);
        let mut fk = db.prepare("PRAGMA foreign_key_check")?;
        let mut violations = fk.query([])?;
        let mut ok = true;
        while let Some(row) = violations.next()? {
            let parent = row.get::<_, String>(2)?;
            if label != "backup" || tables.get(&parent).is_none_or(|t| t.backup) {
                ok = false;
                break;
            }
        }
        report
            .checks
            .insert(format!("{prefix} foreign_key_check"), ok);
        Ok(())
    }
}

pub(crate) fn sidecars(dir: &Path, label: &str, report: &mut Report) -> Result<()> {
    let mut clean = true;
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name().to_ascii_lowercase();
        clean &= !["-journal", "-shm", "-wal"]
            .iter()
            .any(|suffix| name.to_string_lossy().ends_with(suffix));
    }
    report
        .checks
        .insert(format!("{label} directory free of sidecars"), clean);
    Ok(())
}

pub(super) fn fields(
    db: &Connection,
    schema: &str,
) -> rusqlite::Result<BTreeSet<(String, String)>> {
    db.prepare(
        "SELECT t.name,c.name FROM pragma_table_list t JOIN pragma_table_xinfo(t.name,?1) c
        WHERE t.schema=?1 AND t.type IN ('table','virtual','shadow') AND c.hidden<>1
        AND (t.name NOT GLOB 'sqlite_*' OR t.name='sqlite_sequence')",
    )?
    .query_map([schema], |r| Ok((r.get(0)?, r.get(1)?)))?
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scratch_attaches_inputs_read_only() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("snapshot #1.db");
        Connection::open(&path)?.execute_batch("CREATE TABLE sample(id INTEGER PRIMARY KEY)")?;
        let input = Input::inspect(&path, "source", false, &mut Report::default())?;
        let db = scratch()?;
        input.attach(&db, "source")?;
        assert!(db.is_readonly("source")?);
        assert!(!db.query_row("PRAGMA trusted_schema", [], |r| r.get::<_, bool>(0))?);
        Ok(())
    }
}
