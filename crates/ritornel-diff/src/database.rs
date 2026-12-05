use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use ritornel_store::{SystemClock, migrate};
use rusqlite::{Connection, OpenFlags};
use url::Url;

use crate::{Report, Result};

pub(crate) struct Input {
    uri: Url,
    pub(crate) clean: bool,
}

impl Input {
    pub(crate) fn inspect(
        path: &Path,
        label: &str,
        mode: bool,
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
        if mode {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let ok = fs::metadata(&canonical)?.permissions().mode() & 0o7777 == 0o600;
                report
                    .checks
                    .insert(format!("{label} {name} mode 0600"), ok);
            }
        }
        Ok(Self { uri, clean })
    }

    pub(crate) fn open(&self) -> Result<Connection> {
        let db = Connection::open_with_flags(
            self.uri.as_str(),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )?;
        db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")?;
        Ok(db)
    }

    pub(crate) fn attach(&self, scratch: &Connection) -> Result<()> {
        scratch.execute("ATTACH ?1 AS hub", [self.uri.as_str()])?;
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
        // Use table-valued pragmas so input identifiers never become executable SQL.
        let columns = |db: &Connection| -> rusqlite::Result<BTreeMap<String, String>> {
            db.prepare(
                "SELECT t.name, json_group_array(json_array(c.name,c.type,c.pk)
                        ORDER BY c.cid) FROM pragma_table_list t JOIN pragma_table_xinfo(t.name) c
                        WHERE t.schema='main' AND t.type IN ('table','virtual')
                        AND t.name NOT GLOB 'sqlite_*' GROUP BY t.name",
            )?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect()
        };
        let actual = columns(db)?;
        let mut expected = columns(reference)?;
        if label == "backup" {
            expected.retain(|name, _| {
                actual.contains_key(name) || tables.get(name).is_some_and(|table| table.backup)
            });
        }
        report.checks.insert(
            format!("{label} {} table columns", self.name()),
            actual == expected,
        );
        let prefix = format!("{label} {}", self.name());
        let ok: bool = db.query_row("PRAGMA integrity_check", [], |r| {
            Ok(r.get::<_, String>(0)? == "ok")
        })?;
        report
            .checks
            .insert(format!("{prefix} integrity_check"), ok);
        let ok = db
            .prepare("PRAGMA foreign_key_check")?
            .query([])?
            .next()?
            .is_none();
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
