//! `library.db`, from `v0.1` to `v0.2`.
//!
//! Before `v0.2`, the server changed `library.db` in place, a numbered
//! migration at a time. The importer checks the source schema against its ledger,
//! then brings a scratch copy through the frozen migrations ([`IN_PLACE`]).
//! It copies the resulting rows into a fresh `0001_initial` database, folding
//! current bindings into placements and discarding historical resolver decisions.

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};

use ritornel_contract::Id;
use ritornel_store::SystemClock;
use ritornel_store::migrate::{self, Migrated, Migration};
use rusqlite::backup::NO_PROGRESS;
use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, MAIN_DB, OptionalExtension, Transaction};
use tempfile::{NamedTempFile, PersistError, TempDir};

use crate::library_history;
use crate::server_db::{Ejection, SkipChoice, V01Server};
use crate::{
    Error, Ledger, Source, first_read, folder, intact, linked, private_tempdir, read_only, refused,
    scratch, staged, unlike_sidecar, vacant, with_suffix, write_new,
};

/// In-place migrations of `library.db`, each by its number and file name.
macro_rules! shipped {
    ($($version:literal $name:literal)*) => {
        [$(Migration {
            version: $version,
            name: $name,
            sql: include_str!(concat!("../migrations/library/", $name, ".sql")),
        }),*]
    };
}

/// The in-place migrations of `library.db`, as they shipped: `v0.1`'s
/// thirteen, then three made before `v0.2` started over. A library whose
/// ledger holds any first part of them is imported.
pub const IN_PLACE: [Migration; 16] = shipped! {
    1 "0001_library"
    2 "0002_fold_search_text"
    3 "0003_claim_and_love_indexes"
    4 "0004_observation_recording_correction"
    5 "0005_artist_keys"
    6 "0006_alias_spellings_and_unbind"
    7 "0007_delivery_sender"
    8 "0008_spotify_streams"
    9 "0009_corrections"
    10 "0010_actor_attribution"
    11 "0011_external_players"
    12 "0012_portable_sync"
    13 "0013_mtp_zune_sync"
    14 "0014_device_skip_choice"
    15 "0015_member_anchored_identity_and_curation_decision"
    16 "0016_resolver_task_and_catalog_revisions"
};

/// The rows a library import wrote, by `v0.2` table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Copied {
    /// Each table, by name, and how many rows went into it.
    pub tables: Vec<(String, i64)>,
    /// Unreferenced orphan artists skipped during import.
    pub pruned_artists: i64,
    /// Single-artist credits skipped alongside pruned orphan artists.
    pub pruned_artist_credits: i64,
}

impl fmt::Display for Copied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "{:<34} {:>9}", "v0.2 library.db", "rows")?;
        for (table, rows) in &self.tables {
            writeln!(f, "{table:<34} {rows:>9}")?;
        }
        for (label, count) in [
            ("pruned orphan artists", self.pruned_artists),
            ("pruned orphan artist credits", self.pruned_artist_credits),
        ] {
            writeln!(f, "{label:<34} {count:>9}")?;
        }
        Ok(())
    }
}

/// Brings `connection` forward through the first `upto` of [`IN_PLACE`], as
/// the server did before `v0.2`, with the `search_fold` function `0002`
/// calls.
pub fn in_place(
    connection: &mut Connection,
    upto: usize,
) -> Result<Migrated, ritornel_store::Error> {
    let migrations = IN_PLACE.get(..upto).ok_or(ritornel_store::Error::Invalid(
        "there are 16 in-place migrations",
    ))?;
    connection.create_scalar_function(
        "search_fold",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            Ok(ctx
                .get::<Option<String>>(0)?
                .as_deref()
                .map(ritornel_domain::normalize::fold))
        },
    )?;
    let migrated = migrate::run(connection, migrations, &SystemClock);
    let removed = connection.remove_function("search_fold", 1);
    migrated.and_then(|migrated| removed.map(|()| migrated).map_err(Into::into))
}

/// Imports the `v0.1` `library.db` at `source` into a new `v0.2` one at
/// `destination`, with [`write_new`], and says how many rows went into each
/// table.
///
/// It refuses a database that is damaged, holds no library, has a ledger
/// that is not a first part of [`IN_PLACE`] as shipped, or has tables that
/// were changed after the migrations made them. A hub's cutover is
/// [`import_hub`], which adds what the hub's `server.db` holds for the
/// library.
pub fn import(source: &Path, destination: &Path) -> Result<Copied, Error> {
    let v01 = open(source)?;
    vacant(destination)?;
    // Removed only after the database it is attached to is closed.
    let scratch = scratch(folder(destination))?;
    write_new(destination, |connection| {
        fill(&v01, &scratch, connection, &[], |_| Ok(()))
    })
}

/// Imports a hub: the `v0.1` `library.db` and `server.db` in the folder
/// `source` into new `v0.2` ones in the folder `destination`, whose own
/// folder must be there.
///
/// The library takes the sync skip choices and device ejections `v0.1` kept
/// in `server.db`, at the revision the library is at. Before it writes
/// anything, it refuses a `server.db` that `v0.2` would not open the library
/// with, a `destination` that would put a file or folder where SQLite looks
/// for a source database or its journal or WAL, and what [`import`] and
/// [`V01Server::open`] refuse.
///
/// Both new files are written and on disk before either is put in place. If
/// `destination` is not there, they are put in a new folder beside it that
/// only its owner may open on Unix, which is then renamed to it. If it is,
/// they are moved into it one after the other, and if the second cannot be,
/// the first is removed again. Stopped between the two, it leaves
/// `library.db` there without `server.db`, which an import again refuses
/// until `library.db` is removed.
pub fn import_hub(source: &Path, destination: &Path) -> Result<(Copied, Ledger), Error> {
    if destination.as_os_str().is_empty() {
        return Err(refused("name a folder to import the hub into"));
    }
    apart(source, destination)?;
    for name in ["library.db", "server.db"] {
        vacant(&destination.join(name))?;
    }
    let server = V01Server::open(&source.join("server.db"))?;
    let library = open(&source.join("library.db"))?;
    hub(&server, &library)?;
    let keep = server.referenced_artist_uuids()?;
    let staging = match destination.symlink_metadata() {
        Ok(_) => None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Some(private_tempdir(folder(destination))?)
        }
        Err(error) => return Err(error.into()),
    };
    let into = staging.as_ref().map_or(destination, TempDir::path);
    let scratch = scratch(into)?;
    let (library_file, copied) = staged(into, |connection| {
        fill(&library, &scratch, connection, &keep, |tx| {
            take(tx, &server.skip_choices()?, &server.ejections()?)
        })
    })?;
    scratch.close()?;
    let (server_file, ledger) = staged(into, |connection| server.fill(connection))?;
    let library_at = into.join("library.db");
    library_file
        .persist_noclobber(&library_at)
        .map_err(|error| error.error)?;
    if let Err(PersistError { error, .. }) = server_file.persist_noclobber(into.join("server.db")) {
        // A file in the folder made for them goes with it.
        let unlinked = staging.is_none().then(|| std::fs::remove_file(&library_at));
        return Err(match unlinked {
            Some(Err(unlinked)) => Error::Io(std::io::Error::other(format!(
                "server.db could not be put in place ({error}), nor library.db removed again \
                 ({unlinked}): remove {} before importing again",
                library_at.display()
            ))),
            _ => error.into(),
        });
    }
    // The folder that now lists the new files.
    let listing = match staging {
        None => destination,
        Some(staging) => {
            sync(staging.path())?;
            std::fs::rename(staging.path(), destination)?;
            // Renamed, it is no longer there to be removed when dropped.
            let _ = staging.keep();
            folder(destination)
        }
    };
    sync(listing).map_err(|error| {
        Error::Io(std::io::Error::other(format!(
            "library.db and server.db are in {}, but the folder's list of files may not be on \
             disk: {error}",
            destination.display()
        )))
    })?;
    Ok((copied, ledger))
}

/// Opens the `v0.1` library at `source` without writing to it, and refuses
/// it unless it can be imported.
fn open(source: &Path) -> Result<Source, Error> {
    let v01 = read_only(source)?;
    check(&v01).map_err(|error| first_read(source, error))?;
    Ok(v01)
}

/// Refuses a `destination` that is, or would hold, a `v0.1` database in
/// `source`, or a journal or WAL of one, where SQLite would take what is
/// made for the database's own, or that is named as a journal or WAL is.
fn apart(source: &Path, destination: &Path) -> Result<(), Error> {
    // Folders may not tell `Server.db` from `server.db`.
    let lower = |path: &Path| PathBuf::from(path.to_string_lossy().to_lowercase());
    // Where the folder will be, links followed, and the files made in it.
    let made = lower(&match destination.canonicalize() {
        Ok(real) => real,
        Err(_) => folder(destination)
            .canonicalize()
            .map_err(|error| refused(format!("{}: {error}", folder(destination).display())))?
            .join(destination.file_name().unwrap_or_default()),
    });
    let made = ["library.db", "server.db"].map(|new| made.join(new));
    for name in ["library.db", "server.db"] {
        // A source that is not there is refused when it is opened.
        let files = [
            source.canonicalize().map(|source| source.join(name)),
            source.join(name).canonicalize(),
        ];
        for file in files.into_iter().flatten() {
            for suffix in ["", "-journal", "-wal", "-shm"] {
                let taken = lower(&with_suffix(&file, suffix));
                if made.iter().any(|made| made.starts_with(&taken)) {
                    return Err(refused(format!(
                        "{} would put a file or folder at {}{suffix}, which SQLite reads with a \
                         v0.1 database: name another folder",
                        destination.display(),
                        file.display()
                    )));
                }
            }
        }
    }
    // Folders may not tell `café-wal` from `cafe\u{301}-wal` either, or a
    // source's WAL from it under another spelling.
    unlike_sidecar(destination)
}

/// Refuses a `server.db` that `v0.2` would not open `library` with when it
/// starts: one that is not the server the library's hub pointer names, or
/// does not say it is that library's hub, unless it has no role yet and no
/// hub, when `v0.2` finishes making it the hub.
fn hub(server: &V01Server, library: &Connection) -> Result<(), Error> {
    let (library_id, hub): (Vec<u8>, Option<Vec<u8>>) = library.query_row(
        "SELECT m.library_id, s.public_id
         FROM library_meta m LEFT JOIN server s ON s.id = m.hub_server_id",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let ours: Option<bool> = server
        .connection
        .query_row(
            "SELECT server_id IS ?1
                    AND ((role = 'hub' AND library_id IS ?2)
                         OR (role = 'unassigned' AND NOT EXISTS (SELECT 1 FROM hub_link)))
             FROM server_identity",
            (hub, library_id),
            |row| row.get(0),
        )
        .optional()?;
    if ours != Some(true) {
        return Err(refused(
            "this server.db is not the library's hub's: import the hub's own with its \
             library.db, or a satellite's alone",
        ));
    }
    Ok(())
}

/// Puts a hub's sync skip choices and device ejections from its `server.db`
/// into its library.
fn take(
    transaction: &Transaction<'_>,
    skips: &[SkipChoice],
    ejections: &[Ejection],
) -> Result<(), Error> {
    let failed = |from, into| move |source| Error::Copy { from, into, source };
    for skip in skips {
        let written = transaction
            .execute(
                "INSERT INTO device_skip_choice
                   (device_id, action_uuid, device_object_id, signature, updated_at_ms, rev)
                 SELECT t.id, ?2, ?3, ?4, ?5, m.rev
                 FROM device t, library_meta m WHERE t.public_uuid = ?1",
                (
                    skip.target_uuid,
                    skip.action_uuid,
                    skip.sync_object_id,
                    &skip.signature,
                    skip.updated_at_ms,
                ),
            )
            .map_err(failed("sync_choice", "device_skip_choice"))?;
        if written == 0 {
            return Err(refused(
                "a sync skip choice in server.db is for a device the library does not have",
            ));
        }
    }
    // Of two ejections that differ, neither is surely the later: clocks
    // step, and the two copies may have gone their own ways.
    for ejection in ejections {
        let written = transaction
            .execute(
                "UPDATE device SET ejected_at_ms = ?2,
                   rev = iif(ejected_at_ms IS NULL, (SELECT rev FROM library_meta), rev)
                 WHERE public_uuid = ?1 AND coalesce(ejected_at_ms, ?2) = ?2",
                (ejection.target_uuid, ejection.ejected_at_ms),
            )
            .map_err(failed("sync_eject", "device"))?;
        if written == 0 {
            return Err(refused(
                "a device ejection in server.db is for a device the library does not have, or \
                 differs from the one the library holds",
            ));
        }
    }
    Ok(())
}

/// Writes the list of files in `folder` to its disk, on Unix, where a
/// folder opens as a file.
fn sync(folder: &Path) -> Result<(), Error> {
    if cfg!(unix) {
        std::fs::File::open(folder)?.sync_all()?;
    }
    Ok(())
}

/// Fills `connection`, a new database, from `v01`, a checked library, by
/// way of a copy in `scratch`, an empty file. `also` is run on it after
/// its rows are in and before it is committed. It says how many rows each
/// table then holds.
fn fill(
    v01: &Connection,
    scratch: &NamedTempFile,
    connection: &mut Connection,
    keep_artists: &[[u8; 16]],
    also: impl FnOnce(&Transaction<'_>) -> Result<(), Error>,
) -> Result<Copied, Error> {
    let Some(scratch_path) = scratch.path().to_str() else {
        return Err(refused(format!(
            "{}: SQLite cannot attach a path that is not UTF-8",
            scratch.path().display()
        )));
    };
    // The source was read whole when it was checked, so what fails here is
    // the scratch file.
    v01.backup(MAIN_DB, scratch_path, NO_PROGRESS)?;
    let mut forward = Connection::open(scratch_path)?;
    // In WAL mode, it would leave a WAL beside it if anything fails.
    forward.pragma_update(None, "journal_mode", "DELETE")?;
    in_place(&mut forward, IN_PLACE.len())?;
    forward.close().map_err(|(_, error)| error)?;
    migrate::run(connection, migrate::LIBRARY, &SystemClock)?;
    connection.execute("ATTACH DATABASE ?1 AS v01", [scratch_path])?;
    let copied = commit(connection, keep_artists, also);
    // Detached before the scratch file is removed, as Windows needs.
    let detached = connection.execute_batch("DETACH DATABASE v01");
    copied.and_then(|copied| detached.map(|()| copied).map_err(Error::from))
}

/// Copies the attached `v01` into `connection` with `also`, in one
/// transaction, and says how many rows each table then holds.
fn commit(
    connection: &mut Connection,
    keep_artists: &[[u8; 16]],
    also: impl FnOnce(&Transaction<'_>) -> Result<(), Error>,
) -> Result<Copied, Error> {
    connection.pragma_update(None, "foreign_keys", false)?;
    let transaction = connection.transaction()?;
    ritornel_store::cold::register(&transaction)?;
    let (tables, pruned_artists, pruned_artist_credits) = copy(&transaction, keep_artists)?;
    also(&transaction)?;
    linked(&transaction, "")?;
    let mut copied = Copied {
        pruned_artists,
        pruned_artist_credits,
        ..Default::default()
    };
    for table in tables {
        let rows = transaction.query_row(
            &format!("SELECT count(*) FROM main.\"{table}\""),
            [],
            |row| row.get(0),
        )?;
        copied.tables.push((table, rows));
    }
    transaction.commit()?;
    Ok(copied)
}

/// Refuses a `v0.1` library that cannot be taken forward.
fn check(v01: &Connection) -> Result<(), Error> {
    intact(v01)?;
    let not_ours = || refused("this is not a Ritornel library.db: it has no migration ledger");
    let at = migrate::check_compatible(v01, &IN_PLACE).map_err(|error| match error {
        ritornel_store::Error::ForeignDatabase => not_ours(),
        error => refused(format!(
            "this library.db's migrations are not those v0.1 shipped: {error}"
        )),
    })?;
    if at == 0 {
        return Err(not_ours());
    }
    let mut shipped = Connection::open_in_memory()?;
    in_place(&mut shipped, at)?;
    same_schema(&shipped, v01, at)?;
    let names = v01
        .prepare("SELECT name FROM schema_migration ORDER BY version")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let ran = IN_PLACE.map(|shipped| shipped.name);
    if names != ran.get(..at).unwrap_or_default() {
        return Err(refused(
            "this library.db's migrations were renamed after v0.1 ran them",
        ));
    }
    linked(v01, "the database is damaged: ")?;
    let libraries: i64 =
        v01.query_row("SELECT count(*) FROM library_meta", [], |row| row.get(0))?;
    if libraries == 0 {
        return Err(refused(
            "this library.db holds no library: create one under v0.1, or start v0.2 without it",
        ));
    }
    normalizer_version(v01, "")?;
    Ok(())
}

/// Refuses unless `v01` has every table, index, trigger and view `shipped`,
/// which the first `at` of [`IN_PLACE`] made, has, made by the same SQL but
/// for its comments and spacing, and nothing else. A library made by an
/// early build keeps the comments its tables were first made with. SQLite's
/// planner statistics are not schema.
fn same_schema(shipped: &Connection, v01: &Connection, at: usize) -> Result<(), Error> {
    type Object = (String, String, String, Option<String>);
    let objects = |db: &Connection| -> Result<BTreeSet<Object>, Error> {
        let mut statement = db.prepare(
            "SELECT type, name, tbl_name, sql FROM sqlite_schema
             WHERE name NOT LIKE 'sqlite\\_stat%' ESCAPE '\\'",
        )?;
        let rows = statement
            .query_map([], |row| {
                let sql: Option<String> = row.get(3)?;
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    sql.as_deref().map(bare),
                ))
            })?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    };
    let (shipped, found) = (objects(shipped)?, objects(v01)?);
    if let Some((kind, name, ..)) = shipped.symmetric_difference(&found).next() {
        return Err(refused(format!(
            "this library.db's schema differs from what v0.1's first {at} migrations made, at \
             the {kind} {name}: it was changed after they made it"
        )));
    }
    Ok(())
}

/// `sql` as SQLite reads it, without its comments, and with every run of
/// white space one space, or none beside a parenthesis, comma or semicolon.
fn bare(sql: &str) -> String {
    // No token runs on into one of these.
    let tight = |c: char| matches!(c, '(' | ')' | ',' | ';');
    let mut words = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    let mut space = false;
    while let Some(c) = chars.next() {
        match c {
            '-' if chars.peek() == Some(&'-') => {
                while chars.next_if(|&next| next != '\n').is_some() {}
                space = true;
                continue;
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut last = ' ';
                for next in chars.by_ref() {
                    if (last, next) == ('*', '/') {
                        break;
                    }
                    last = next;
                }
                space = true;
                continue;
            }
            ' ' | '\t' | '\n' | '\r' | '\x0c' => {
                space = true;
                continue;
            }
            _ => {}
        }
        if space && words.chars().next_back().is_some_and(|last| !tight(last)) && !tight(c) {
            words.push(' ');
        }
        space = false;
        words.push(c);
        // A doubled quote inside one ends it and starts another at once,
        // and is kept as it was.
        let close = match c {
            '\'' | '"' | '`' => c,
            '[' => ']',
            _ => continue,
        };
        for next in chars.by_ref() {
            words.push(next);
            if next == close {
                break;
            }
        }
    }
    words
}

/// Copies every row of every table but the ledger from the attached `v01`,
/// with its row ID, and names the tables. Current bindings are folded into
/// placements, and listening history is taken into the records `v0.2` keeps
/// ([`library_history`]). The new tables' triggers are set aside while it
/// does, as they were not there when many of the rows were first written, and
/// the tables FTS5 keeps for the search index are copied as they are.
fn copy(
    transaction: &Transaction<'_>,
    keep: &[[u8; 16]],
) -> Result<(Vec<String>, i64, i64), Error> {
    let triggers: Vec<(String, String)> = transaction
        .prepare("SELECT name, sql FROM main.sqlite_schema WHERE type = 'trigger' ORDER BY rowid")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (name, _) in &triggers {
        transaction.execute_batch(&format!("DROP TRIGGER main.\"{name}\""))?;
    }
    let tables: Vec<(String, String, bool)> = transaction
        .prepare(
            "SELECT name, type, wr FROM pragma_table_list
             WHERE schema = 'main' AND type IN ('table', 'shadow')
               AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' AND name <> 'schema_migration'
             ORDER BY name",
        )?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<Result<_, _>>()?;
    let inconsistent: bool = transaction.query_row(
        "SELECT EXISTS (SELECT 1 FROM v01.library_command c JOIN v01.library_revision r
           ON r.rev = c.rev WHERE (r.command_id IS NOT NULL AND c.command_id <> r.command_id)
             OR c.method <> r.method OR c.created_at_ms <> r.committed_at_ms)
         OR EXISTS (SELECT 1 FROM v01.library_command GROUP BY rev HAVING count(*) > 1)
         OR EXISTS (SELECT 1 FROM v01.library_revision r LEFT JOIN v01.library_command c USING (rev)
            WHERE coalesce(r.command_id, c.command_id) IS NOT NULL
            GROUP BY coalesce(r.command_id, c.command_id) HAVING count(*) > 1)",
        [],
        |row| row.get(0),
    )?;
    if inconsistent {
        return Err(refused("a command receipt disagrees with its revision"));
    }
    copy_sources(transaction)?;
    let meta_norm = normalizer_version(transaction, "v01.")?.to_string();
    let (pruned_artists, pruned_artist_credits) = prune_orphan_artists(transaction, keep)?;
    let mut copied = Vec::new();
    let mut play_event = None;
    for (table, kind, without_rowid) in tables {
        match table.as_str() {
            table if library_history::TABLES.contains(&table) => {}
            "artist_tile_shelf" | "listener_recording_state" | "album_play_totals" => {}
            "placement" => copy_placements(transaction)?,
            "source" => {} // Already copied so artist pictures can find their folders.
            "listener" => copy_listeners(transaction)?,
            "history_endpoint" => copy_unchanged_with(
                transaction,
                "history_endpoint",
                &kind,
                without_rowid,
                &[
                    (
                        "cursor_json",
                        "(SELECT c.cursor_json FROM v01.history_cursor c
                          WHERE c.endpoint_id = history_endpoint.id)",
                    ),
                    (
                        "cursor_updated_at_ms",
                        "(SELECT c.updated_at_ms FROM v01.history_cursor c
                          WHERE c.endpoint_id = history_endpoint.id)",
                    ),
                ],
                "",
            )?,
            "import_run" => copy_unchanged_with(
                transaction,
                "import_run",
                &kind,
                without_rowid,
                &[
                    (
                        "state",
                        "coalesce((SELECT state FROM v01.import_run_event e
                                   WHERE e.run_id = import_run.id ORDER BY e.id DESC LIMIT 1),
                                  'applied')",
                    ),
                    (
                        "applied_at_ms",
                        "coalesce((SELECT at_ms FROM v01.import_run_event e
                                   WHERE e.run_id = import_run.id AND e.state = 'applied'
                                   ORDER BY e.id ASC LIMIT 1),
                                  import_run.created_at_ms)",
                    ),
                    (
                        "undone_at_ms",
                        "(SELECT CASE WHEN state = 'undone' THEN at_ms END
                          FROM v01.import_run_event e
                          WHERE e.run_id = import_run.id ORDER BY e.id DESC LIMIT 1)",
                    ),
                ],
                "",
            )?,
            "artist_image" => transaction.execute_batch(
                "INSERT INTO main.artist_image
                   (id, artist_id, kind, image_id, folder_id, path, matched_by,
                    source, chosen_by, rev)
                 SELECT p.id, p.artist_id, p.kind, p.picture_id, f.id, p.path, p.matched_by,
                        p.source, p.chosen_by, p.rev
                 FROM v01.artist_picture p JOIN v01.picture_folder old ON old.id = p.folder_id
                 JOIN main.source f ON f.role = 'pictures' AND f.public_uuid = old.public_id",
            )?,
            "library_revision" => transaction.execute_batch(
                "INSERT INTO main.library_revision
                   (rev, command_uuid, method, actor_session_uuid, actor_kind, committed_at_ms,
                    request_fingerprint, result_json, catalog_revision)
                 SELECT r.rev, coalesce(r.command_id, c.command_id), r.method, r.client_session_pid,
                        r.client_kind, r.committed_at_ms, c.request_fingerprint, c.result_json,
                        coalesce(c.catalog_revision, 0)
                 FROM v01.library_revision r LEFT JOIN v01.library_command c ON c.rev = r.rev",
            )?,
            "sidecar" => copy_sidecars(transaction)?,
            "source_item_revision" => copy_revisions(transaction)?,
            "source_item_facts" => copy_facts(transaction)?,
            "lookup_response" => transaction.execute_batch(
                "INSERT INTO main.lookup_response
                   (id, catalogue, request_kind, request_key, includes, status, body_zstd,
                    body_hash, received_at_ms, rev)
                 SELECT id, catalogue, request_kind, request_key, includes, status,
                        zstd_compress(body), body_hash, received_at_ms, rev
                 FROM v01.lookup_response",
            )?,
            "library_meta" => copy_unchanged_with(
                transaction,
                "library_meta",
                &kind,
                without_rowid,
                &[("normalizer_version", &meta_norm)],
                "",
            )?,
            "play_event" => play_event = Some((kind, without_rowid)),
            _ => {
                let filter = match table.as_str() {
                    "entity" | "artist" => " WHERE id NOT IN (SELECT id FROM temp._prune_artist)",
                    "artist_credit" => {
                        " WHERE id NOT IN (SELECT id FROM temp._prune_artist_credit)"
                    }
                    "artist_credit_name" => concat!(
                        " WHERE artist_credit_id NOT IN ",
                        "(SELECT id FROM temp._prune_artist_credit)"
                    ),
                    _ => "",
                };
                copy_unchanged_with(transaction, &table, &kind, without_rowid, &[], filter)?;
            }
        }
        copied.push(table);
    }
    // A completed replacement journal names the old lifetime, final key and
    // issuance time. Ambiguous historical rows have no proven predecessor.
    transaction.execute_batch(
        "WITH candidates AS (
             SELECT o.id, a.object_id, count(*) OVER (PARTITION BY o.id) AS new_matches,
                    count(*) OVER (PARTITION BY a.id) AS action_matches
             FROM main.sync_action a JOIN main.sync_run r ON r.id = a.run_id
             JOIN main.device_object old ON old.id = a.object_id
             JOIN main.device_object o ON o.epoch_id = r.epoch_id
               AND o.device_id = a.device_id AND o.object_key = a.object_key
               AND o.track_id = a.track_id AND o.source_revision_id = a.source_revision_id
               AND o.written_at_ms = max(a.issued_at_ms, old.written_at_ms)
             WHERE old.id < o.id AND a.state = 'done' AND a.kind IN ('replace', 'retag')
         )
         UPDATE main.device_object SET replaces_object_id = c.object_id
         FROM candidates c WHERE device_object.id = c.id
           AND c.new_matches = 1 AND c.action_matches = 1;
         WITH pruned AS (
             SELECT o.id, old.id AS old_id,
                    count(*) OVER (PARTITION BY o.id) AS new_matches,
                    count(*) OVER (PARTITION BY old.id) AS old_matches
             FROM main.device_object o
             JOIN main.device_object old
               ON old.device_id = o.device_id AND old.epoch_id = o.epoch_id
              AND old.object_key = o.object_key AND old.end_reason = 'replaced'
              AND old.ended_at_ms = o.written_at_ms AND old.id < o.id
             WHERE o.replaces_object_id IS NULL
               AND NOT EXISTS (
                 SELECT 1 FROM main.device_object used
                 WHERE used.replaces_object_id = old.id
               )
               AND NOT EXISTS (
                 SELECT 1 FROM main.device_object other
                 WHERE other.device_id = o.device_id AND other.epoch_id = o.epoch_id
                   AND other.written_at_ms = old.ended_at_ms
                   AND other.id <> o.id AND other.id > old.id
                   AND other.replaces_object_id IS NULL
               )
         )
         UPDATE main.device_object SET replaces_object_id = p.old_id
         FROM pruned p WHERE device_object.id = p.id
           AND p.new_matches = 1 AND p.old_matches = 1",
    )?;
    clear_pending_keys(transaction)?;
    library_history::take(transaction)?;
    if let Some((kind, without_rowid)) = play_event {
        copy_unchanged_with(
            transaction,
            "play_event",
            &kind,
            without_rowid,
            &[
                (
                    "is_ours",
                    "EXISTS (SELECT 1 FROM main.play_event_observation peo
                             JOIN main.history_observation o ON o.id = peo.observation_id
                             WHERE peo.play_event_id = play_event.id
                               AND peo.role = 'primary'
                               AND o.kind IN ('capture', 'device_log', 'device_counter'))",
                ),
                (
                    "heard_album_id",
                    "(SELECT a.heard_album_id FROM v01.play_event_album a
                      WHERE a.play_event_id = play_event.id)",
                ),
                (
                    "album_spelling",
                    "(SELECT a.spelling FROM v01.play_event_album a
                      WHERE a.play_event_id = play_event.id)",
                ),
            ],
            "",
        )?;
    }
    transaction
        .execute_batch("DROP TABLE temp._prune_artist; DROP TABLE temp._prune_artist_credit;")?;
    for (_, sql) in &triggers {
        transaction.execute_batch(sql)?;
    }
    Ok((copied, pruned_artists, pruned_artist_credits))
}

fn normalizer_version(db: &Connection, prefix: &str) -> Result<i64, Error> {
    let sql = format!(
        "SELECT CAST(value_json AS BLOB) FROM {prefix}library_setting
         WHERE key = 'identity.versions'"
    );
    let Some(bytes): Option<Vec<u8>> = db.query_row(&sql, [], |r| r.get(0)).optional()? else {
        return Ok(1);
    };
    let map: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(&bytes)
        .map_err(|e| refused(format!("invalid identity.versions: {e}")))?;
    match map.get("normalizer") {
        None | Some(serde_json::Value::Null) => Ok(1),
        Some(v) => v
            .as_i64()
            .filter(|&n| n > 0)
            .ok_or_else(|| refused("invalid identity.versions normalizer version")),
    }
}

fn sync_rule_artist_uuids(json: &str) -> Result<Vec<[u8; 16]>, Error> {
    let root: serde_json::Value = serde_json::from_str(json)
        .map_err(|e| refused(format!("invalid sync_rule query_json: {e}")))?;
    let mut out = Vec::new();
    let mut stack: Vec<&serde_json::Value> =
        root.pointer("/query/filter/where").into_iter().collect();
    while let Some(node) = stack.pop() {
        let Some(obj) = node.as_object() else {
            continue;
        };
        match obj.get("is").and_then(|v| v.as_str()) {
            Some("by_artist" | "with_artist") => {
                out.extend(
                    obj.get("artistId")
                        .and_then(|v| v.as_str())
                        .and_then(parse_artist_uuid),
                );
            }
            Some("artists") => {
                if let Some(ids) = obj.get("artistIds").and_then(|v| v.as_array()) {
                    out.extend(
                        ids.iter()
                            .filter_map(|v| v.as_str().and_then(parse_artist_uuid)),
                    );
                }
            }
            Some("all" | "any" | "not") => {
                if let Some(of) = obj.get("of").and_then(|v| v.as_array()) {
                    stack.extend(of);
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

fn parse_artist_uuid(text: &str) -> Option<[u8; 16]> {
    let lower = text.to_ascii_lowercase();
    if let Ok(id) = lower.parse::<Id>() {
        return Some(*id.as_bytes());
    }
    let hex = lower
        .strip_prefix("artist_")
        .or_else(|| lower.strip_prefix("art_"))?;
    ritornel_contract::hex::decode_array(hex)
}

/// Drops kept artists (from curation records, sync rules, and `keep_uuids`)
/// out of `{temp_table}` (`id`, `entity_id`) using `{prefix}artist`.
pub fn exclude_kept_artists(
    conn: &Connection,
    temp_table: &str,
    prefix: &str,
    curation: &str,
    keep_uuids: &[[u8; 16]],
) -> Result<(), Error> {
    let mut rm_id = conn.prepare(&format!("DELETE FROM {temp_table} WHERE entity_id = ?1"))?;
    let mut cur = conn.prepare(&format!(
        "SELECT record FROM {curation} WHERE kind IN ('metadata_edit', 'entity_merge')"
    ))?;
    for rec in cur.query_map([], |r| r.get::<_, String>(0))? {
        let v: serde_json::Value = serde_json::from_str(&rec?)
            .map_err(|e| refused(format!("invalid curation_decision record: {e}")))?;
        if v.get("entityKind").and_then(|k| k.as_str()) == Some("artist") {
            for k in ["entityId", "fromEntityId", "toEntityId"] {
                if let Some(id) = v.get(k).and_then(|n| n.as_i64()) {
                    rm_id.execute([id])?;
                }
            }
        }
    }
    let mut rm_uuid = conn.prepare(&format!(
        "DELETE FROM {temp_table} \
         WHERE id IN (SELECT id FROM {prefix}artist WHERE public_id = ?1)"
    ))?;
    for uuid in keep_uuids {
        rm_uuid.execute([uuid.as_slice()])?;
    }
    let mut rules = conn.prepare(&format!("SELECT query_json FROM {prefix}sync_rule"))?;
    for rule in rules.query_map([], |r| r.get::<_, String>(0))? {
        for uuid in sync_rule_artist_uuids(&rule?)? {
            rm_uuid.execute([uuid.as_slice()])?;
        }
    }
    let mut conflicts = conn.prepare(&format!(
        "SELECT payload_json FROM {prefix}history_ingest_conflict"
    ))?;
    for payload in conflicts.query_map([], |r| r.get::<_, String>(0))? {
        let v: serde_json::Value = serde_json::from_str(&payload?)
            .map_err(|e| refused(format!("invalid history_ingest_conflict payload: {e}")))?;
        if v.get("contextKind").and_then(|k| k.as_str()) == Some("artist")
            && let Some(uuid) = v
                .get("contextRef")
                .and_then(|r| r.as_str())
                .and_then(parse_artist_uuid)
        {
            rm_uuid.execute([uuid.as_slice()])?;
        }
    }
    Ok(())
}

fn prune_orphan_artists(tx: &Transaction<'_>, keep: &[[u8; 16]]) -> Result<(i64, i64), Error> {
    tx.execute_batch(
        "CREATE TEMP TABLE _prune_artist (id INTEGER PRIMARY KEY, entity_id INTEGER NOT NULL);
         INSERT INTO temp._prune_artist (id, entity_id) SELECT a.id, a.id FROM v01.artist a
         WHERE a.id NOT IN (SELECT artist_id FROM v01.artist_picture)
           AND a.id NOT IN (SELECT artist_id FROM v01.artist_key)
           AND a.id NOT IN (SELECT artist_id FROM v01.heard_artist WHERE artist_id IS NOT NULL
             UNION SELECT library_artist_id FROM v01.heard_artist
             WHERE library_artist_id IS NOT NULL)
           AND a.id NOT IN (SELECT artist_id FROM v01.artist_credit_name
             WHERE artist_credit_id IN (SELECT artist_credit_id FROM v01.artist_credit_name
               GROUP BY artist_credit_id HAVING count(DISTINCT artist_id) > 1))
           AND a.id NOT IN (SELECT artist_id FROM v01.artist_credit_name
             WHERE artist_credit_id IN (
               SELECT display_artist_credit_id FROM v01.recording
               WHERE display_artist_credit_id IS NOT NULL
               UNION SELECT display_artist_credit_id FROM v01.release
               WHERE display_artist_credit_id IS NOT NULL
               UNION SELECT display_artist_credit_id FROM v01.track_appearance
               WHERE display_artist_credit_id IS NOT NULL))
           AND a.id NOT IN (SELECT entity_id FROM v01.entity_origin_memory)
           AND a.id NOT IN (SELECT entity_id FROM v01.entity_emptied_memory)
           AND a.id NOT IN (SELECT entity_id FROM v01.entity_successor
             UNION SELECT successor_id FROM v01.entity_successor)
           AND a.public_id NOT IN (SELECT context_ref FROM v01.observation_listen
             WHERE context_kind = 'artist' AND context_ref IS NOT NULL);",
    )?;
    exclude_kept_artists(
        tx,
        "temp._prune_artist",
        "v01.",
        "v01.curation_decision",
        keep,
    )?;
    tx.execute_batch(
        "CREATE TEMP TABLE _prune_artist_credit (id INTEGER PRIMARY KEY);
         INSERT INTO temp._prune_artist_credit (id) SELECT DISTINCT artist_credit_id
         FROM v01.artist_credit_name WHERE artist_id IN (SELECT id FROM temp._prune_artist);",
    )?;
    Ok((
        tx.query_row("SELECT count(*) FROM temp._prune_artist", [], |r| r.get(0))?,
        tx.query_row("SELECT count(*) FROM temp._prune_artist_credit", [], |r| {
            r.get(0)
        })?,
    ))
}

/// Only MTP uploads awaiting a device-assigned key used a placeholder.
/// Its suffix is the plan action ID. The journal ID also includes the run.
fn clear_pending_keys(tx: &Transaction<'_>) -> Result<(), Error> {
    let mut pending = tx.prepare(
        "SELECT a.id, a.public_id, r.public_id, a.object_key,
                a.kind IN ('add', 'replace') AND a.state <> 'done'
         FROM v01.sync_action a JOIN v01.sync_run r ON r.id = a.run_id
         WHERE a.object_key LIKE 'pending:%' AND EXISTS (
           SELECT 1 FROM v01.sync_target_identity i
           WHERE i.target_id = a.target_id AND i.transport = 'mtp')",
    )?;
    let mut clear = tx.prepare("UPDATE main.sync_action SET object_key = NULL WHERE id = ?1")?;
    let mut rows = pending.query([])?;
    while let Some(row) = rows.next()? {
        let invalid = || refused("unrecognized pending object key on an MTP device");
        let key: String = row.get(3)?;
        let action: Id = key
            .strip_prefix("pending:")
            .ok_or_else(invalid)?
            .parse()
            .map_err(|_| invalid())?;
        let mut hash = blake3::Hasher::new();
        hash.update(b"ritornel-sync-run-action");
        hash.update(&row.get::<_, [u8; 16]>(2)?);
        hash.update(action.as_bytes());
        let journal: [u8; 16] = row.get(1)?;
        if !row.get::<_, bool>(4)? || hash.finalize().as_bytes().first_chunk() != Some(&journal) {
            return Err(invalid());
        }
        clear.execute([row.get::<_, i64>(0)?])?;
    }
    Ok(())
}

fn copy_unchanged_with(
    tx: &Transaction<'_>,
    table: &str,
    kind: &str,
    without_rowid: bool,
    extra: &[(&str, &str)],
    filter: &str,
) -> Result<(), Error> {
    let old_table = match table {
        "device" => "sync_target",
        "device_identity" => "sync_target_identity",
        "device_epoch" => "sync_target_epoch",
        "device_object" => "sync_object",
        "device_unmanaged" => "sync_unmanaged",
        "track" => "track_appearance",
        "image" => "picture",
        "revision_image" => "revision_picture",
        same => same,
    };
    let columns = |schema, table: &str| -> Result<Vec<String>, Error> {
        Ok(tx
            .prepare("SELECT name FROM pragma_table_info(?1, ?2) ORDER BY cid")?
            .query_map([table, schema], |row| row.get(0))?
            .collect::<Result<_, _>>()?)
    };
    let old = columns("v01", old_table)?;
    let mut into = Vec::new();
    let mut from = Vec::new();
    if !without_rowid {
        into.push("rowid".to_owned());
        from.push("rowid".to_owned());
    }
    for name in columns("main", table)? {
        if let Some((_, expr)) = extra.iter().find(|&&(col, _)| col == name) {
            into.push(format!("\"{name}\""));
            from.push((*expr).to_owned());
            continue;
        }
        let source = if old.contains(&name) {
            name.as_str()
        } else {
            match name.as_str() {
                "public_uuid" => "public_id",
                "library_uuid" => "library_id",
                "captured_at_ms" => "captured_at_utc_ms",
                "received_at_ms" => "received_at_utc_ms",
                "sent_at_ms" => "sent_at_utc_ms",
                "event_at_ms" => "event_at_utc_ms",
                "local_date_ymd" => "local_date",
                "target_from_ms" => "target_from_utc_ms",
                "target_to_ms" => "target_to_utc_ms",
                "device_id" => "target_id",
                "device_object_id" => "sync_object_id",
                "track_id" => "appearance_id",
                "device_run_nonce" => "session_pid",
                "command_uuid" if table == "sync_run" => "command_id",
                "image_id" => "picture_id",
                "display_image_id" => "display_picture_id",
                "external_key" => "source_key",
                "usb_vendor_id" => "usb_vid",
                "usb_product_id" => "usb_pid",
                same => same,
            }
        };
        let pid = source
            .strip_suffix("_uuid")
            .map(|stem| format!("{stem}_pid"));
        let source = pid
            .as_ref()
            .filter(|pid| old.contains(pid))
            .map_or(source, String::as_str);
        if old.iter().any(|column| column == source) {
            into.push(format!("\"{name}\""));
            from.push(format!("\"{source}\""));
        }
    }
    let into = into.join(", ");
    let from = from.join(", ");
    if kind == "shadow" {
        tx.execute(&format!("DELETE FROM main.\"{table}\""), [])?;
    }
    tx.execute(
        &format!(
            "INSERT INTO main.\"{table}\" ({into}) \
             SELECT {from} FROM v01.\"{old_table}\"{filter}"
        ),
        [],
    )?;
    Ok(())
}

fn copy_listeners(tx: &Transaction<'_>) -> Result<(), Error> {
    let mut read_listeners =
        tx.prepare("SELECT id, public_id, name, zones_rev, rev FROM v01.listener ORDER BY id")?;
    let mut read_periods = tx.prepare(
        "SELECT zone_name, valid_from_ms, valid_to_ms
         FROM v01.listener_zone_period
         WHERE listener_id = ?1
         ORDER BY valid_from_ms IS NOT NULL, valid_from_ms, zone_name, id",
    )?;
    let mut insert = tx.prepare(
        "INSERT INTO main.listener (id, public_uuid, name, zone_periods_json, zones_rev, rev)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    let mut rows = read_listeners.query([])?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let periods = read_periods
            .query_map([id], |p| {
                Ok(serde_json::json!({
                    "zone": p.get::<_, String>(0)?,
                    "fromMs": p.get::<_, Option<i64>>(1)?,
                    "toMs": p.get::<_, Option<i64>>(2)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let json = serde_json::to_string(&periods).map_err(std::io::Error::from)?;
        insert.execute((
            id,
            row.get::<_, Vec<u8>>(1)?,
            row.get::<_, String>(2)?,
            json,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
        ))?;
    }
    Ok(())
}

fn copy_sources(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "INSERT INTO main.source
           (id, role, public_uuid, server_id, name, kind, manage_tags, manage_layout,
            created_at_ms, rev)
         SELECT (SELECT coalesce(max(id), 0) FROM v01.source_instance)
                  + row_number() OVER (ORDER BY id),
                'root', public_id, server_id, name, kind, manage_tags, manage_layout,
                created_at_ms, rev
         FROM v01.library_root;
         INSERT INTO main.source (id, role, public_uuid, kind, name, root_id, created_at_ms, rev)
         SELECT i.id, 'items', i.public_id, i.kind, i.name, r.id, i.created_at_ms, i.rev
         FROM v01.source_instance i LEFT JOIN v01.library_root old ON old.id = i.root_id
         LEFT JOIN main.source r ON r.role = 'root' AND r.public_uuid = old.public_id;
         INSERT INTO main.source (role, public_uuid, server_id, name, kind, created_at_ms, rev)
         SELECT 'pictures', public_id, server_id, name, 'pictures', created_at_ms, rev
         FROM v01.picture_folder ORDER BY id;",
    )?;
    Ok(())
}

fn copy_sidecars(tx: &Transaction<'_>) -> Result<(), Error> {
    if let Some(id) = tx
        .query_row(
            "SELECT s.id FROM v01.sidecar s WHERE NOT EXISTS
               (SELECT 1 FROM v01.sidecar_revision r
                WHERE r.id = s.current_revision_id AND r.sidecar_id = s.id) LIMIT 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
    {
        return Err(refused(format!("sidecar {id} has no current revision")));
    }
    tx.execute_batch(
        "INSERT INTO main.sidecar
           (id, source_instance_id, rel_path, current, content_hash, content_zstd,
            observed_at_ms, content_rev, size_bytes, mtime_ms, missing_since_ms,
            first_seen_at_ms, rev)
         SELECT r.id, s.source_instance_id, s.rel_path, r.id IS s.current_revision_id,
                r.content_hash, zstd_compress(r.content), r.observed_at_ms, r.rev,
                s.size_bytes, s.mtime_ms, s.missing_since_ms, s.first_seen_at_ms, s.rev
         FROM v01.sidecar_revision r JOIN v01.sidecar s ON s.id = r.sidecar_id;",
    )?;
    Ok(())
}

fn copy_revisions(tx: &Transaction<'_>) -> Result<(), Error> {
    let mut read = tx.prepare(
        "SELECT id, source_item_id, revision_no, payload_hash, payload_json, audio_asset_id,
                observed_at_ms, rev FROM v01.source_item_revision",
    )?;
    let mut insert = tx.prepare(
        "INSERT INTO main.source_item_revision
           (id, source_item_id, revision_no, payload_hash, payload_zstd, audio_asset_id,
            observed_at_ms, rev, container, scan_error_kind, scan_error_message,
            opus_output_gain_q8)
         VALUES (?1, ?2, ?3, ?4, zstd_compress(?5), ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
    )?;
    let mut rows = read.query([])?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let payload = row
            .get_ref(4)?
            .as_str()
            .map_err(|_| refused("invalid source item payload type"))?;
        let json: serde_json::Value = serde_json::from_str(payload)
            .map_err(|err| refused(format!("invalid source item revision {id}: {err}")))?;
        let text = |path| json.pointer(path).and_then(serde_json::Value::as_str);
        insert.execute((
            id,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, Vec<u8>>(3)?,
            payload,
            row.get::<_, Option<i64>>(5)?,
            row.get::<_, i64>(6)?,
            row.get::<_, i64>(7)?,
            text("/container"),
            text("/error/kind"),
            text("/error/message"),
            json.pointer("/audio/opus_output_gain_q8")
                .and_then(serde_json::Value::as_i64),
        ))?;
    }
    Ok(())
}

fn copy_facts(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "INSERT INTO main.source_item_facts
           (revision_id, extractor_version, claims_json, has_mbid, has_original_date_year, rev)
         SELECT revision_id, extractor_version, claims_json, has_mbid, has_original_date_year, rev
         FROM v01.source_item_facts;
         INSERT INTO main.source_item_facts
           (revision_id, extractor_version, claims_json, has_mbid, has_original_date_year,
            gain_read, track_gain_db, track_peak, album_gain_db, album_peak, rev)
         SELECT revision_id, 0, '[]', 0, 0, 1, track_gain_db, track_peak, album_gain_db,
                album_peak, rev FROM v01.revision_replay_gain WHERE true
         ON CONFLICT (revision_id) DO UPDATE SET
           gain_read = 1, track_gain_db = excluded.track_gain_db, track_peak = excluded.track_peak,
           album_gain_db = excluded.album_gain_db, album_peak = excluded.album_peak,
           rev = max(source_item_facts.rev, excluded.rev);",
    )?;
    Ok(())
}

fn copy_placements(tx: &Transaction<'_>) -> Result<(), Error> {
    use ritornel_store::{SelectSpec, sql_row};

    sql_row! {
        struct LegacyBinding {
            item: i64 = "a.source_item_id",
            recording: i64 = "a.recording_id",
            track: Option<i64> = "a.appearance_id",
            release: Option<i64> = "ta.release_id",
            release_group: Option<i64> = "r.release_group_id",
            method: String = "d.method",
            by_user: bool = "d.actor_kind <> 'resolver'",
            needs_review: bool = "d.needs_review",
            evidence: String = "d.evidence_json",
            rev: i64 = "a.rev",
        }
    }
    let mut read = tx.prepare(&LegacyBinding::select_sql(
        "FROM v01.assignment a
         JOIN v01.identity_decision d ON d.id = a.decision_id
         LEFT JOIN v01.track_appearance ta ON ta.id = a.appearance_id
         LEFT JOIN v01.release r ON r.id = ta.release_id
         WHERE a.superseded_at_ms IS NULL",
    ))?;
    let mut insert = tx.prepare(
        "INSERT INTO main.placement
           (source_item_id, recording_id, track_id, release_id, release_group_id,
            method, by_user, needs_review, across_albums, rev)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
    )?;
    for binding in read.query_map([], LegacyBinding::decode)? {
        let b = binding?;
        let evidence: serde_json::Value = serde_json::from_str(&b.evidence).map_err(|error| {
            refused(format!(
                "invalid match evidence for source item {}: {error}",
                b.item
            ))
        })?;
        let across_albums = evidence.get("across_albums").is_some_and(|v| !v.is_null());
        insert.execute((
            b.item,
            b.recording,
            b.track,
            b.release,
            b.release_group,
            b.method,
            b.by_user,
            b.needs_review,
            across_albums,
            b.rev,
        ))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::bare;

    #[test]
    fn bare_normalizes_like_sqlite() {
        for (sql, same) in [
            ("x INTEGER /* note */)", "x INTEGER)"),
            ("t ( /**/ x , y )", "t(x,y)"),
            ("a/*c*/b", "a b"),
            ("CREATE/*x*/TABLE t", "CREATE TABLE t"),
            ("a -- to the end", "a"),
            ("a /*/ b */ c", "a c"),
            ("a/**/b", "a b"),
        ] {
            assert_eq!(bare(sql), bare(same), "{sql}");
        }
        for (sql, other) in [
            ("a\u{a0}b", "a b"),
            ("a\u{2003}b", "a b"),
            ("'a''b'", "'a' 'b'"),
            ("'a /* b */ c'", "'a c'"),
            ("- -1", "--1"),
        ] {
            assert_ne!(bare(sql), bare(other), "{sql}");
        }
    }
}
