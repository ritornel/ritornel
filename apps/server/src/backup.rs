//! Backups: a copy of this server's databases in a folder of its own, taken
//! on demand and before a database is migrated. See "Backups and
//! pre-migration snapshots" in docs/internals/server.md.
//!
//! A backup is written to a place named outside the data directory, since
//! a copy that lives beside what it copies is lost with it. With no place
//! named there is no backup. A migration then still keeps a copy in the
//! data directory's `backups/`, which is a way back from that migration
//! and nothing more, and is never called a backup.
//!
//! ```text
//! <place>/ritornel-backup-2026-11-21-170102/
//!   server.db     this server: its identity, its queue, listens not yet delivered
//!   library.db    the library, with the listening history, on its hub
//!   config.toml   the settings, if there were any
//!   backup.json   what was copied, when and why
//!   README.txt    how to restore it
//! ```
//!
//! On-demand backups take a consistent WAL snapshot with `VACUUM INTO` on a
//! read-only connection, then strip derived tables and ephemeral cache rows
//! before syncing (no Last.fm API credentials), while
//! pre-migration snapshots copy each whole database with `VACUUM INTO`, beside
//! the writer so the server goes on playing and recording. The two are copied
//! one after the other, not at one
//! moment: a listen open in the copy of `server.db` may already be in the
//! copy of `library.db`, which keeps its own and records the other as a
//! conflict when the listen is delivered after a restore. A root, written
//! to `server.db` and then to `library.db` by `sources.add` and
//! `images.import`, is never half in a backup: those writes hold
//! [`Backups::writing_both`], and a backup waits for them and holds them
//! off while it copies. The folder is
//! written under a name that begins with a dot and is renamed once
//! everything in it is whole, so a folder with the plain name is a backup
//! that finished.
//!
//! A place holds the backups of one data directory, which
//! `ritornel-data-dir.txt` in it names on its first line. The first backup
//! there makes the file, only if no other writer has, and removes it again
//! if the backup fails. A copy of a data directory carries its settings,
//! and with them where its backups go, and its databases, and with them the
//! same server and library IDs: only the data directory's path tells the
//! copy from what it copied. So a server whose data directory is not the
//! one named writes no backup there. A place that older versions wrote to
//! without the file belongs to the data directory of the earliest backup in
//! it, and a place whose owner is in doubt is written to by no one.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError, RwLock, RwLockReadGuard};

use ritornel_contract::local::Preparing;
use ritornel_contract::{BackupReason, Id};
#[cfg(feature = "lastfm")]
use ritornel_engine::backup::has_service_session;
use ritornel_engine::backup::{
    Database, MigrationState, Pending, copy_database, copy_durable_library, copy_durable_server,
    hold_sending, pending_migrations, recorded_id, recorded_schema, restore_library_database,
    sha256_file, unbind_scrobbling, verify_server_database,
};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::data_dir::DataDir;
use crate::error::io_error;
use crate::platform::{
    close_to_others, copy_dir_security, create_new_private_dir, create_private_dir,
    create_private_file, no_hard_links, open_lock_file_no_follow, open_root_subdir,
    open_subdir_no_follow, plain_path, rename_dir, rename_new_file, replace_empty_dir,
    same_opened_file, sync_dir, take_lock,
};

/// The version of `backup.json`.
const MANIFEST_VERSION: u32 = 1;

/// The file in a place for backups that names, on its first line, the data
/// directory whose backups it holds.
pub(crate) const OWNER_FILE: &str = "ritornel-data-dir.txt";

/// What follows the first line of [`OWNER_FILE`].
const OWNER_NOTE: &str = "
This folder holds the backups of the Ritornel data directory named on the
first line. A server started on any other data directory, such as a copy of
this one, writes no backup here. If that data directory has moved, or a
backup of it was restored to a new place that replaces it, put the new path
on the first line.
";

/// What a backup's folder says about restoring it, taken from the data
/// directory `from`.
fn readme(from: &Path, about: About, reason: BackupReason) -> String {
    let mut ids = String::new();
    if let Some(server) = about.server_id {
        ids.push_str(&format!("Server ID:  {server}\n"));
    }
    if let Some(library) = about.library_id {
        ids.push_str(&format!("Library ID: {library}\n"));
    }
    if !ids.is_empty() {
        ids.insert(0, '\n');
    }
    let (what_is_inside, how_to_restore) = match reason {
        BackupReason::OnDemand => (
            "server.db and, when present, library.db hold the durable state of each\n\
             database (derived projections are rebuilt during restore): server.db first, then\n\
             library.db.",
            "To restore it, stop the server and run a matching Ritornel build:\n  \
             ritornel-server restore <this-backup-folder> --data-dir <empty-data-dir>\n\
             using an empty directory such as the one above (schema and library format versions\n\
             must match this backup), then start the server on that directory.",
        ),
        BackupReason::BeforeMigration => (
            "server.db and library.db are whole SQLite databases, each a consistent copy\n\
             of that database as it was before migration: server.db first, then library.db.",
            "To restore it, stop the server, and put server.db, library.db and, if it is\n\
             here, config.toml into an empty data directory, such as the one above. Then\n\
             start the server on that directory.",
        ),
    };
    format!(
        "\
A backup of a Ritornel server, taken by the server itself, of the data
directory

  {from}
{ids}
{what_is_inside} The two can differ by what happened in between: a listen still
being heard in server.db may have ended, and reached your history, by the
time library.db was copied. Restored, the history in library.db is kept as
it is, and the copy of that listen in server.db is set aside. backup.json
says when the backup was taken, why, and what each file is.

{how_to_restore} Keep server.db and library.db together:
the library names the server that may write it, and that server is the one
in server.db.

Restored to the data directory above, and started with the same backup
folder setting (--backup-dir, RITORNEL_BACKUP_DIR or backup_dir in
config.toml), the server writes its backups where it did before.

A server started on any other data directory writes no backups into a folder
that holds the backups of the data directory above. When {OWNER_FILE} beside
this backup names that data directory, this folder is one of those. To back
up a data directory restored to a new place, give it a backup folder of its
own. If it replaces the data directory above, put its new path on the first
line of {OWNER_FILE} instead.

To look inside without changing anything: sqlite3 -readonly library.db
",
        from = from.display(),
    )
}

/// Default number of on-demand backups retained when pruning an owned folder.
const DEFAULT_KEEP: usize = 30;

/// Warning shown when an active Last.fm session exists without API credentials.
#[cfg(feature = "lastfm")]
pub(crate) const MISSING_LASTFM_CREDENTIALS_WARNING: &str = "\
warning: backup had an active Last.fm session, but backups never store \
SCROBL_API_KEY, SCROBL_API_SECRET, or lastfm.env; configure SCROBL_API_KEY and \
SCROBL_API_SECRET or place lastfm.env (mode 0600) in the data directory";

/// What the README adds when the server copied scrobbles to Last.fm.
const UNBOUND: &str = "
This server scrobbles to Last.fm. A server started on this backup, wherever
it is put back, has scrobbling off until you turn it on again with
`ritornelctl lastfm scrobbling on`: the server it was taken from may still be
scrobbling as the same account.
";

/// What the README adds when the library copied has a Last.fm account.
const HELD: &str = "
This library has a Last.fm account. A server started on it scrobbles nothing
to Last.fm until that account has imported from there, which it does by
itself: Last.fm may already have taken plays after the backup was taken.
";

/// What the README always explains about Last.fm API credentials.
const OMIT_CREDENTIALS: &str = "
Last.fm API credentials (SCROBL_API_KEY, SCROBL_API_SECRET, and lastfm.env)
are never written into backups. If you used Last.fm scrobbling or history
import, set SCROBL_API_KEY and SCROBL_API_SECRET or place lastfm.env (mode
0600) in the restored data directory before starting the server.
";

/// A backup that could not be taken.
#[derive(Debug)]
pub(crate) enum BackupError {
    /// No place is named for backups.
    NoPlace,
    /// The place named is not a folder that is there.
    Missing(PathBuf),
    /// The place named is, as it resolves now, in the data directory.
    Inside(PathBuf),
    /// The place named holds the backups of another data directory.
    Foreign {
        place: PathBuf,
        /// The data directory whose backups it holds.
        owner: PathBuf,
        /// The data directory of this server.
        ours: PathBuf,
    },
    /// Whose backups the place named holds cannot be told.
    Unclear { place: PathBuf, why: String },
    /// Another backup is being taken.
    Busy,
    /// A file could not be written.
    Io {
        doing: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
    /// A database could not be copied.
    Copy(&'static str, ritornel_engine::Error),
}

impl fmt::Display for BackupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoPlace => f.write_str(
                "no backup folder is named: give `ritornel-server serve --backup-dir`, set \
                 RITORNEL_BACKUP_DIR, or put backup_dir in config.toml",
            ),
            Self::Missing(path) => write!(
                f,
                "the backup folder {} is not there: is its disk connected?",
                path.display()
            ),
            Self::Inside(path) => write!(
                f,
                "the backup folder {} is inside the data directory, where a backup is lost with \
                 what it copies",
                path.display()
            ),
            Self::Foreign { place, owner, ours } => write!(
                f,
                "the backup folder {place} holds the backups of the data directory {owner}, not of \
                 this one, {ours}. Give this data directory a backup folder of its own with \
                 `ritornel-server serve --backup-dir`, RITORNEL_BACKUP_DIR or backup_dir in \
                 config.toml. If this data directory replaces that one, moved or restored to a \
                 new place, put {ours} on the first line of {marker} instead",
                place = plain_path(place).display(),
                owner = plain_path(owner).display(),
                ours = plain_path(ours).display(),
                marker = plain_path(&place.join(OWNER_FILE)).display(),
            ),
            Self::Unclear { place, why } => write!(
                f,
                "cannot tell whose backups the backup folder {place} holds: {why}. Put the path of \
                 the data directory whose backups it holds on the first line of {marker}, or give \
                 this data directory a backup folder of its own with `ritornel-server serve \
                 --backup-dir`, RITORNEL_BACKUP_DIR or backup_dir in config.toml",
                place = plain_path(place).display(),
                marker = plain_path(&place.join(OWNER_FILE)).display(),
            ),
            Self::Busy => f.write_str("a backup is already being taken"),
            Self::Io {
                doing,
                path,
                source,
            } => write!(f, "cannot {doing} {}: {source}", path.display()),
            Self::Copy(file, error) => write!(f, "cannot copy {file}: {error}"),
        }
    }
}

fn io(doing: &'static str, path: &Path) -> impl FnOnce(std::io::Error) -> BackupError {
    let path = path.to_owned();
    move |source| BackupError::Io {
        doing,
        path,
        source,
    }
}

/// A backup that was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Taken {
    /// Its folder.
    pub(crate) path: PathBuf,
    /// When it began, as Unix milliseconds.
    pub(crate) at_ms: i64,
    pub(crate) reason: BackupReason,
}

/// What a backup records about the server, when it is known.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct About {
    pub(crate) server_id: Option<Id>,
    pub(crate) library_id: Option<Id>,
    pub(crate) server_schema: Option<i64>,
    pub(crate) library_schema: Option<i64>,
}

/// The backups a running server takes: where they go, and one at a time.
#[derive(Debug, Default)]
pub(crate) struct Backups {
    place: Option<PathBuf>,
    taking: Mutex<()>,
    /// Held to read by a write to both databases, and to write by a backup
    /// while it copies them.
    both: RwLock<()>,
}

impl Backups {
    pub(crate) fn new(place: Option<PathBuf>) -> Self {
        Self {
            place,
            taking: Mutex::new(()),
            both: RwLock::new(()),
        }
    }

    /// Held by a write that changes `server.db` and then `library.db`, as
    /// adding a root does, for as long as it writes them: a backup waits for
    /// it, so that no backup holds one database's half of it without the
    /// other's. It is taken before the library's lock, and after the one a
    /// folder is registered under.
    pub(crate) fn writing_both(&self) -> RwLockReadGuard<'_, ()> {
        self.both.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// What a backup holds while it is taken.
    #[cfg(test)]
    pub(crate) fn alone(&self) -> std::sync::RwLockWriteGuard<'_, ()> {
        self.both.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// The folder backups go to, if one is named.
    pub(crate) fn place(&self) -> Option<&Path> {
        self.place.as_deref()
    }

    /// Takes a backup now, of the databases in `dir` as they are.
    pub(crate) fn take(
        &self,
        dir: &DataDir,
        at_ms: i64,
        reason: BackupReason,
        about: About,
    ) -> Result<Taken, BackupError> {
        let place = self.place.as_deref().ok_or(BackupError::NoPlace)?;
        let _taking = self.taking.try_lock().map_err(|_| BackupError::Busy)?;
        let taken = {
            let _both = self.both.write().unwrap_or_else(PoisonError::into_inner);
            to_place(dir, place, at_ms, reason, about)?
        };
        if reason == BackupReason::OnDemand
            && let Err(error) = prune(place, dir.root(), DEFAULT_KEEP, Some(&taken.path))
        {
            warn!(%error, "could not prune older backups");
        }
        Ok(taken)
    }
}

/// Writes a backup into a place named for backups: one that is there,
/// outside the data directory, and that holds no other data directory's
/// backups. A place that is no one's yet is claimed first, and given up
/// again if the backup fails.
fn to_place(
    dir: &DataDir,
    place: &Path,
    at_ms: i64,
    reason: BackupReason,
    about: About,
) -> Result<Taken, BackupError> {
    outside(dir, place)?;
    if !place.is_dir() {
        return Err(BackupError::Missing(place.to_owned()));
    }
    let claimed = claim(place, &resolved(dir.root()))?;
    write(dir, place, at_ms, reason, about).inspect_err(|_| {
        if claimed {
            // The place is left as it was found, with no file naming
            // whose it is.
            let _ = std::fs::remove_file(place.join(OWNER_FILE));
            let _ = sync_dir(place);
        }
    })
}

/// Makes sure `place` holds the backups of the data directory `ours`, as
/// resolved, and answers whether this call is what made it so. A place
/// that holds another's is refused, before anything is written in it.
fn claim(place: &Path, ours: &Path) -> Result<bool, BackupError> {
    match owner(place)? {
        Owner::Named(owner) | Owner::Inferred(owner) if !same_dir(&owner, ours) => {
            return Err(foreign(place, owner, ours));
        }
        Owner::Named(_) => return Ok(false),
        Owner::Inferred(_) | Owner::Unknown => {}
    }
    match name_owner(place, ours) {
        Ok(()) => Ok(true),
        // Another writer named its owner since: the place is this data
        // directory's only if it named this one.
        Err(BackupError::Io { source, .. })
            if source.kind() == std::io::ErrorKind::AlreadyExists =>
        {
            match owner(place)? {
                Owner::Named(owner) if same_dir(&owner, ours) => Ok(false),
                Owner::Named(owner) | Owner::Inferred(owner) => Err(foreign(place, owner, ours)),
                Owner::Unknown => Err(unclear(place, format!("{OWNER_FILE} came and went"))),
            }
        }
        Err(error) => Err(error),
    }
}

fn foreign(place: &Path, owner: PathBuf, ours: &Path) -> BackupError {
    BackupError::Foreign {
        place: place.to_owned(),
        owner,
        ours: ours.to_owned(),
    }
}

fn unclear(place: &Path, why: String) -> BackupError {
    BackupError::Unclear {
        place: place.to_owned(),
        why,
    }
}

/// Whose backups a place holds.
#[derive(Debug)]
enum Owner {
    /// The data directory [`OWNER_FILE`] names.
    Named(PathBuf),
    /// With no [`OWNER_FILE`], as older versions left a place: the data
    /// directory of the earliest backup in it.
    Inferred(PathBuf),
    /// No one's yet: no [`OWNER_FILE`] and no backup.
    Unknown,
}

/// Whose backups `place` holds. Whatever leaves that in doubt is an error,
/// never taken for a place that is no one's.
fn owner(place: &Path) -> Result<Owner, BackupError> {
    let file = place.join(OWNER_FILE);
    match std::fs::symlink_metadata(&file) {
        Ok(found) if found.is_file() => return named(place, &file).map(Owner::Named),
        // A link, even one that leads nowhere, or a folder.
        Ok(_) => return Err(unclear(place, format!("{OWNER_FILE} is not a plain file"))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(unclear(place, format!("cannot read {OWNER_FILE}: {error}"))),
    }
    inferred(place)
}

/// The data directory on the first line of [`OWNER_FILE`], as an editor
/// may leave it: after a byte-order mark, and ending in `\r\n`.
fn named(place: &Path, file: &Path) -> Result<PathBuf, BackupError> {
    let bytes = std::fs::read(file)
        .map_err(|error| unclear(place, format!("cannot read {OWNER_FILE}: {error}")))?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| unclear(place, format!("{OWNER_FILE} is not UTF-8 text")))?;
    let first = text
        .trim_start_matches('\u{feff}')
        .lines()
        .next()
        .unwrap_or_default();
    if first.trim().is_empty() {
        return Err(unclear(
            place,
            format!("{OWNER_FILE} names no data directory on its first line"),
        ));
    }
    let path = PathBuf::from(first);
    if !path.is_absolute() {
        return Err(unclear(
            place,
            format!("{OWNER_FILE} names {first}, which is not an absolute path"),
        ));
    }
    Ok(path)
}

/// The data directory of the earliest backup in `place`, by when each was
/// taken, for a place older versions wrote to without [`OWNER_FILE`].
fn inferred(place: &Path) -> Result<Owner, BackupError> {
    let cannot_list = |error: std::io::Error| unclear(place, format!("cannot list it: {error}"));
    let mut found = Vec::new();
    for entry in std::fs::read_dir(place).map_err(cannot_list)? {
        let path = entry.map_err(cannot_list)?.path();
        // Its name as it is, so one that is not UTF-8 is looked at too.
        let is_backup = path
            .file_name()
            .is_some_and(|name| name.as_encoded_bytes().starts_with(b"ritornel-backup-"));
        if !is_backup {
            continue;
        }
        // What a link leads to, and one that leads nowhere is in doubt.
        let is_dir = std::fs::metadata(&path)
            .map(|found| found.is_dir())
            .map_err(|error| unclear(place, format!("{}: {error}", plain_path(&path).display())))?;
        if !is_dir {
            continue;
        }
        let (at_ms, from) = taken_from(&path)
            .map_err(|why| unclear(place, format!("{}: {why}", plain_path(&path).display())))?;
        found.push((at_ms, path, from));
    }
    found.sort();
    let Some((earliest, _, from)) = found.first() else {
        return Ok(Owner::Unknown);
    };
    let from_one = found
        .iter()
        .take_while(|(at_ms, ..)| at_ms == earliest)
        .all(|(.., other)| resolved(other) == resolved(from));
    if !from_one {
        return Err(unclear(
            place,
            "its earliest backups were taken at the same moment from different data directories"
                .to_owned(),
        ));
    }
    Ok(Owner::Inferred(from.clone()))
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ManifestSchemas {
    server: Option<i64>,
    library: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    catalog: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resolver: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    normalizer: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    extractor: Option<i64>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    #[serde(default)]
    format: String,
    #[serde(default)]
    version: u32,
    #[serde(default)]
    taken_at: String,
    taken_at_ms: Option<i64>,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    server_version: String,
    server_id: Option<Id>,
    library_id: Option<Id>,
    #[serde(default)]
    schemas: Option<ManifestSchemas>,
    #[serde(default)]
    files: Option<Vec<String>>,
    #[serde(default)]
    digests: Option<BTreeMap<String, String>>,
    from: Option<PathBuf>,
    canonical_from: Option<PathBuf>,
}

fn read_manifest_json(subdir: &crate::platform::OpenedSubdir) -> Result<Manifest, String> {
    let bytes = subdir
        .read_regular_file("backup.json", 1_048_576)
        .map_err(|error| format!("cannot read backup.json: {error}"))?;
    serde_json::from_slice(&bytes).map_err(|error| format!("backup.json is not JSON: {error}"))
}

/// When the backup in `folder` was taken, and from which data directory,
/// as its `backup.json` says.
fn taken_from(folder: &Path) -> Result<(i64, PathBuf), String> {
    let subdir =
        open_root_subdir(folder).map_err(|error| format!("cannot read backup.json: {error}"))?;
    taken_from_manifest(&read_manifest_json(&subdir)?)
}

fn taken_from_manifest(manifest: &Manifest) -> Result<(i64, PathBuf), String> {
    let at_ms = manifest
        .taken_at_ms
        .ok_or("backup.json does not say when it was taken")?;
    let from = manifest
        .canonical_from
        .as_ref()
        .or(manifest.from.as_ref())
        .filter(|from| from.is_absolute())
        .cloned()
        .ok_or("backup.json does not name the data directory it was taken from")?;
    Ok((at_ms, from))
}

/// Whether `path`, as the system resolves it now, is the data directory
/// `ours`, already resolved.
fn same_dir(path: &Path, ours: &Path) -> bool {
    resolved(path) == ours
}

/// Writes [`OWNER_FILE`] in `place`, naming `ours`, if there is none. It
/// is written whole under a dotted name first, then given its own name
/// only if nothing has it, so no reader sees it half written and none is
/// written over. On an error nothing of it is left.
fn name_owner(place: &Path, ours: &Path) -> Result<(), BackupError> {
    // Checked before it is made plain, which on Windows reads it lossily.
    let one_line = ours
        .to_str()
        .is_some_and(|line| !line.contains(['\n', '\r']));
    let shown = plain_path(ours);
    let line = shown.to_str().filter(|_| one_line).ok_or_else(|| {
        unclear(
            place,
            format!(
                "this data directory's path, {}, cannot be written on one line of {OWNER_FILE}",
                shown.display()
            ),
        )
    })?;
    let text = format!("{line}\n{OWNER_NOTE}");
    let file = place.join(OWNER_FILE);
    let partial = reserve_file(place, OWNER_FILE, text.as_bytes())?;
    match rename_new_file(&partial, &file) {
        Ok(()) => {}
        // A disk without hard links, such as FAT or exFAT: the file is
        // made in place, still only if it is not there, and a reader may
        // find it empty for as long as it takes to write.
        Err(error) if no_hard_links(&error) => {
            let _ = std::fs::remove_file(&partial);
            write_synced(&file, text.as_bytes()).inspect_err(|error| {
                if !matches!(error, BackupError::Io { source, .. } if source.kind() == std::io::ErrorKind::AlreadyExists)
                {
                    let _ = std::fs::remove_file(&file);
                }
            })?;
        }
        Err(error) => {
            let _ = std::fs::remove_file(&partial);
            return Err(io("create", &file)(error));
        }
    }
    sync_dir(place).map_err(|error| {
        let _ = std::fs::remove_file(&file);
        io("sync", place)(error)
    })
}

/// Writes `bytes` to a new file in `place` under a dotted name made from
/// `name` that no other writer has, and answers it.
fn reserve_file(place: &Path, name: &str, bytes: &[u8]) -> Result<PathBuf, BackupError> {
    for n in 1..=SAME_SECOND {
        let partial = place.join(format!(".{name}.{n}.partial"));
        match write_synced(&partial, bytes) {
            Ok(()) => return Ok(partial),
            Err(BackupError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                let _ = std::fs::remove_file(&partial);
                return Err(error);
            }
        }
    }
    Err(BackupError::Io {
        doing: "name a new file in",
        path: place.to_owned(),
        source: std::io::Error::from(std::io::ErrorKind::AlreadyExists),
    })
}

/// Whether opening a database would migrate it: [`pending_migrations`],
/// or what a test says.
type IsPending = dyn Fn(&Path, Database) -> Result<Option<Pending>, ritornel_engine::Error>;

/// Before either database is migrated: whether one would be, and if so a
/// copy of both, in the place named or, with none or when it cannot be
/// written, in the data directory's `backups/`. It answers what was
/// written and what failed, for `server.db` to record once it is open.
///
/// Nothing is migrated without a copy: if neither place can be written,
/// the server does not start. `say` is told when the copy begins, and when
/// it is done and the migrations are next.
pub(crate) fn before_migrations(
    dir: &DataDir,
    place: Option<&Path>,
    at_ms: i64,
    pending: &IsPending,
    say: &dyn Fn(Preparing),
) -> Result<BeforeMigrations, crate::Error> {
    let server = pending(&dir.server_db(), Database::Server).map_err(crate::Error::Store)?;
    let library = pending(&dir.library_db(), Database::Library).map_err(crate::Error::Library)?;
    if server.is_none() && library.is_none() {
        return Ok(BeforeMigrations::default());
    }
    let about = About {
        server_id: recorded(&dir.server_db(), Database::Server),
        library_id: recorded(&dir.library_db(), Database::Library),
        server_schema: server.map(|pending| pending.from),
        library_schema: library.map(|pending| pending.from),
    };
    let marker = dir.root().join(MIGRATION_BACKUP);
    let previous = MigrationBackup::read(&marker).filter(|backup| {
        backup.reusable(dir, place, about, at_ms)
            && backup.state.as_ref().is_some_and(|state| {
                state
                    .unchanged(&dir.server_db(), &dir.library_db())
                    .unwrap_or(false)
            })
    });
    let backup = match previous {
        Some(previous) if previous.in_place || place.is_none() => {
            info!(path = %previous.path.display(), "reusing the snapshot from the previous migration attempt");
            previous
        }
        fallback => {
            say(Preparing::Backup);
            let (taken, failed) = snapshot_before(dir, place, at_ms, about, fallback.as_ref())?;
            let backup = MigrationBackup {
                about,
                state: fallback.and_then(|previous| previous.state).or_else(|| {
                    MigrationState::read(&dir.server_db(), &dir.library_db()).inspect_err(|error| {
                        warn!(%error, "could not record database state for migration snapshot reuse");
                    }).ok()
                }),
                server_target: ritornel_engine::SERVER_SCHEMA_VERSION,
                library_target: ritornel_engine::LIBRARY_SCHEMA_VERSION,
                path: taken.path,
                at_ms: taken.at_ms,
                in_place: place.is_some() && failed.is_none(),
                failed,
            };
            if let Err(error) = backup.save(dir, &marker) {
                warn!(%error, path = %marker.display(), "could not record the completed migration snapshot for reuse");
            }
            backup
        }
    };
    say(Preparing::Migration);
    Ok(BeforeMigrations {
        taken: backup.in_place.then_some(Taken {
            path: backup.path,
            at_ms: backup.at_ms,
            reason: BackupReason::BeforeMigration,
        }),
        failed: backup.failed,
    })
}

const REUSE_MS: i64 = 24 * 60 * 60 * 1_000;
const MIGRATION_BACKUP: &str = "migration-backup.json";

#[derive(Serialize, Deserialize)]
struct MigrationBackup {
    #[serde(flatten)]
    about: About,
    state: Option<MigrationState>,
    server_target: i64,
    library_target: i64,
    path: PathBuf,
    at_ms: i64,
    in_place: bool,
    failed: Option<String>,
}

impl MigrationBackup {
    fn read(marker: &Path) -> Option<Self> {
        if !marker.symlink_metadata().ok()?.is_file() {
            return None;
        }
        serde_json::from_reader(std::fs::File::open(marker).ok()?).ok()
    }

    fn reusable(&self, dir: &DataDir, place: Option<&Path>, about: About, at_ms: i64) -> bool {
        if !(self.at_ms..=self.at_ms.saturating_add(REUSE_MS)).contains(&at_ms)
            || self.about != about
            || self.server_target != ritornel_engine::SERVER_SCHEMA_VERSION
            || self.library_target != ritornel_engine::LIBRARY_SCHEMA_VERSION
        {
            return false;
        }
        let Some(parent) = self.path.parent() else {
            return false;
        };
        let destination_matches = if self.in_place {
            place.is_some_and(|place| {
                same_dir(parent, &resolved(place)) && outside(dir, place).is_ok()
            })
        } else {
            same_dir(parent, &resolved(&dir.backups())) && is_inside(parent, dir.root())
        };
        destination_matches
            && self.path.symlink_metadata().is_ok_and(|m| m.is_dir())
            && self
                .path
                .join("backup.json")
                .symlink_metadata()
                .is_ok_and(|m| m.is_file())
            && taken_from(&self.path)
                .is_ok_and(|(at, from)| at == self.at_ms && same_dir(&from, &resolved(dir.root())))
            && ["server.db", "library.db"].into_iter().all(|name| {
                let live = present(&dir.root().join(name));
                let copy = self.path.join(name).symlink_metadata();
                match (live, copy) {
                    (Ok(true), Ok(file)) => file.is_file() && file.len() > 0,
                    (Ok(false), Err(error)) => error.kind() == std::io::ErrorKind::NotFound,
                    _ => false,
                }
            })
    }

    fn save(&self, dir: &DataDir, marker: &Path) -> std::io::Result<()> {
        let temp = tempfile::NamedTempFile::new_in(dir.root())?;
        close_to_others(temp.path())?;
        serde_json::to_writer(temp.as_file(), self)?;
        temp.as_file().sync_all()?;
        temp.persist(marker)?;
        sync_dir(dir.root())
    }
}

pub(crate) fn migrations_finished(dir: &DataDir) {
    let marker = dir.root().join(MIGRATION_BACKUP);
    let cleared = match std::fs::remove_file(&marker) {
        Ok(()) => sync_dir(dir.root()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => Err(error),
    };
    if let Err(error) = cleared {
        warn!(%error, path = %marker.display(), "could not clear the migration snapshot marker");
    }
}

fn snapshot_before(
    dir: &DataDir,
    place: Option<&Path>,
    at_ms: i64,
    about: About,
    fallback: Option<&MigrationBackup>,
) -> Result<(Taken, Option<String>), crate::Error> {
    let reason = BackupReason::BeforeMigration;
    let mut failed = None;
    if let Some(place) = place {
        match to_place(dir, place, at_ms, reason, about) {
            Ok(taken) => {
                info!(path = %taken.path.display(), "backed up before migrating");
                return Ok((taken, None));
            }
            Err(error) => {
                warn!(
                    %error,
                    kept_in = %dir.backups().display(),
                    "the backup before migrating failed; a copy is kept in the data directory instead"
                );
                failed = Some(error.to_string());
            }
        }
    }
    if let Some(previous) = fallback {
        info!(path = %previous.path.display(), "reusing the local migration snapshot");
        return Ok((
            Taken {
                path: previous.path.clone(),
                at_ms: previous.at_ms,
                reason,
            },
            failed,
        ));
    }
    let rollback = dir.backups();
    // A `backups/` that leads out of the data directory, as a link to
    // the folder just refused would, is not written through.
    let leads_out = || crate::Error::Io {
        doing: "copy the databases before migrating them into",
        path: rollback.clone(),
        source: std::io::Error::other("it is a link, or leads out of the data directory"),
    };
    match std::fs::symlink_metadata(&rollback) {
        Ok(found) if found.file_type().is_symlink() => return Err(leads_out()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error("read", &rollback)(error)),
    }
    create_private_dir(&rollback)?;
    if !is_inside(&rollback, dir.root()) {
        return Err(leads_out());
    }
    let kept = write(dir, &rollback, at_ms, reason, about).map_err(|error| crate::Error::Io {
        doing: "copy the databases before migrating them into",
        path: rollback.clone(),
        source: std::io::Error::other(error.to_string()),
    })?;
    info!(path = %kept.path.display(), "kept a copy in the data directory before migrating");
    Ok((kept, failed))
}

/// The ID a database records for itself, as a backup taken before it is
/// migrated says it: one that cannot be read is left out of the backup and
/// does not stop the migration.
fn recorded(path: &Path, database: Database) -> Option<Id> {
    recorded_id(path, database).unwrap_or_else(|error| {
        warn!(%error, path = %path.display(), "the ID this database records could not be read for its backup");
        None
    })
}

/// Refuses a place that resolves, now, into the data directory.
fn outside(dir: &DataDir, place: &Path) -> Result<(), BackupError> {
    if is_inside(place, dir.root()) {
        Err(BackupError::Inside(place.to_owned()))
    } else {
        Ok(())
    }
}

/// [`before_migrations`] as the server runs it: each database is asked
/// whether opening it would migrate it.
pub(crate) fn before_migrating(
    dir: &DataDir,
    place: Option<&Path>,
    at_ms: i64,
    say: &dyn Fn(Preparing),
) -> Result<BeforeMigrations, crate::Error> {
    before_migrations(dir, place, at_ms, &pending_migrations, say)
}

/// What [`before_migrations`] did, for `server.db` to record.
#[derive(Debug, Default)]
pub(crate) struct BeforeMigrations {
    /// The backup written to the place named.
    pub(crate) taken: Option<Taken>,
    /// Why the place named could not be written to.
    pub(crate) failed: Option<String>,
}

/// Whether `path` is `root` or inside it, as the system resolves each: a
/// link is followed as far as the path exists, and `.` and `..` are taken
/// out of the rest. A folder named for backups is asked this when it is
/// named and again before each backup, when what it resolves to may have
/// changed.
pub(crate) fn is_inside(path: &Path, root: &Path) -> bool {
    resolved(path).starts_with(resolved(root))
}

pub(crate) fn resolved(path: &Path) -> PathBuf {
    use std::path::Component;
    // The longest part of the path that is there, as the system resolves
    // it, and then the rest.
    let mut existing = path;
    let mut rest = Vec::new();
    let base = loop {
        if let Ok(real) = existing.canonicalize() {
            break real;
        }
        match (existing.parent(), existing.components().next_back()) {
            (Some(parent), Some(last)) => {
                rest.push(last);
                existing = parent;
            }
            // A root that is not there, such as a drive not connected,
            // is kept as it is.
            _ => break existing.to_path_buf(),
        }
    };
    let mut resolved = base;
    for part in rest.into_iter().rev() {
        match part {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            other => resolved.push(other),
        }
    }
    resolved
}

/// Writes a backup of the databases in `dir` into a new folder in `place`.
fn write(
    dir: &DataDir,
    place: &Path,
    at_ms: i64,
    reason: BackupReason,
    about: About,
) -> Result<Taken, BackupError> {
    // The place is never made: a folder on a disk that is not connected
    // would be made on the disk that holds the data.
    if !place.is_dir() {
        return Err(BackupError::Missing(place.to_owned()));
    }
    let (name, partial) = reserve(place, at_ms, reason)?;
    if let Err(error) = fill(dir, &partial, at_ms, reason, about) {
        // What was written of it is no backup.
        let _ = std::fs::remove_dir_all(&partial);
        return Err(error);
    }
    let finished = publish(&partial, place, &name)?;
    Ok(Taken {
        path: finished,
        at_ms,
        reason,
    })
}

/// A new backup's folder name, and the folder it is written in first.
fn reserve(
    place: &Path,
    at_ms: i64,
    reason: BackupReason,
) -> Result<(String, PathBuf), BackupError> {
    let suffix = match reason {
        BackupReason::OnDemand => "",
        BackupReason::BeforeMigration => "-before-migration",
    };
    reserve_named(place, &format!("ritornel-backup-{}{suffix}", stamp(at_ms)))
}

/// A time as it is put in a folder's name: `2026-11-21-170102`, in UTC,
/// with no colon, which Windows does not allow in a name.
pub(crate) fn stamp(at_ms: i64) -> String {
    let utc = crate::logs::utc(at_ms);
    let (date, time) = utc.split_once('T').unwrap_or((&utc, ""));
    let time: String = time.chars().filter(char::is_ascii_digit).take(6).collect();
    format!("{date}-{time}")
}

/// How many folders of one name and second a place may already hold.
const SAME_SECOND: u32 = 1_000;

/// A new folder's name in `place`, `base` or `base-2` and on, and the
/// folder it is written in first, under a dotted name, which this call
/// makes and no other can: two writers in the same second, in this server
/// or another writing to the same place, take two names.
pub(crate) fn reserve_named(place: &Path, base: &str) -> Result<(String, PathBuf), BackupError> {
    for n in 1..=SAME_SECOND {
        let name = if n == 1 {
            base.to_owned()
        } else {
            format!("{base}-{n}")
        };
        if place.join(&name).exists() {
            continue;
        }
        let partial = place.join(format!(".{name}.partial"));
        match create_new_private_dir(&partial) {
            // Another writer may have finished a folder of this name since
            // it was looked for; then the next name is taken.
            Ok(()) if place.join(&name).exists() => {
                let _ = std::fs::remove_dir(&partial);
            }
            Ok(()) => return Ok((name, partial)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(io("create", &partial)(error)),
        }
    }
    Err(BackupError::Io {
        doing: "name a new folder in",
        path: place.to_owned(),
        source: std::io::Error::from(std::io::ErrorKind::AlreadyExists),
    })
}

/// Makes the folder written under `partial` whole, as `name` in `place`:
/// it is synced, so that its names are kept, renamed, and the place synced,
/// so that the new name is. On Windows, where a folder is not synced, the
/// rename asks to be written through to the disk instead. Each file in it
/// was synced as it was written. On an error nothing of it is left, and it
/// is not to be called whole.
pub(crate) fn publish(partial: &Path, place: &Path, name: &str) -> Result<PathBuf, BackupError> {
    let finished = place.join(name);
    let renamed = sync_dir(partial)
        .map_err(io("sync", partial))
        .and_then(|()| rename_dir(partial, &finished).map_err(io("finish", &finished)));
    if let Err(error) = renamed {
        let _ = std::fs::remove_dir_all(partial);
        return Err(error);
    }
    if let Err(error) = sync_dir(place) {
        // Renamed, it is this writer's alone; unsynced, it is not whole.
        let _ = std::fs::remove_dir_all(&finished);
        return Err(io("sync", place)(error));
    }
    Ok(finished)
}

fn fill(
    dir: &DataDir,
    into: &Path,
    at_ms: i64,
    reason: BackupReason,
    mut about: About,
) -> Result<(), BackupError> {
    let mut files = Vec::new();
    let mut digests = BTreeMap::new();
    let (mut held, mut unbound) = (false, false);
    for (name, source) in [
        ("server.db", dir.server_db()),
        ("library.db", dir.library_db()),
    ] {
        // A server that holds no library has an empty file, or none. A
        // backup of a server that knows itself is none without server.db,
        // which holds who it is, and of one that holds a library none
        // without library.db.
        if !present(&source)? {
            let required = match name {
                "server.db" => about.server_id.is_some(),
                _ => about.library_id.is_some(),
            };
            if required {
                return Err(BackupError::Io {
                    doing: "copy",
                    path: source.clone(),
                    source: std::io::Error::from(std::io::ErrorKind::NotFound),
                });
            }
            continue;
        }
        let copy = into.join(name);
        let copy_err = |error| BackupError::Copy(name, error);
        match (reason == BackupReason::OnDemand, name == "library.db") {
            (true, true) => held = copy_durable_library(&source, &copy, at_ms).map_err(copy_err)?,
            (true, false) => unbound = copy_durable_server(&source, &copy).map_err(copy_err)?,
            (false, true) => {
                copy_database(&source, &copy).map_err(copy_err)?;
                held = hold_sending(&copy, at_ms).map_err(copy_err)?;
            }
            (false, false) => {
                copy_database(&source, &copy).map_err(copy_err)?;
                unbound = unbind_scrobbling(&copy).map_err(copy_err)?;
            }
        }
        // SQLite makes a file anyone may read, and server.db holds this
        // server's signing key.
        close_to_others(&copy).map_err(io("close", &copy))?;
        if reason == BackupReason::OnDemand {
            match name {
                "server.db" => {
                    about.server_id = recorded_id(&copy, Database::Server)
                        .map_err(copy_err)?
                        .or(about.server_id);
                    about.server_schema = recorded_schema(&copy)
                        .map_err(copy_err)?
                        .or(about.server_schema);
                }
                _ => {
                    about.library_id = recorded_id(&copy, Database::Library)
                        .map_err(copy_err)?
                        .or(about.library_id);
                    about.library_schema = recorded_schema(&copy)
                        .map_err(copy_err)?
                        .or(about.library_schema);
                }
            }
        }
        digests.insert(name.to_owned(), sha256_file(&copy).map_err(copy_err)?);
        files.push(name.to_owned());
    }
    let config = dir.config_toml();
    match std::fs::File::open(&config) {
        Ok(mut file) => {
            let meta = file.metadata().map_err(io("inspect", &config))?;
            if !meta.is_file()
                || same_opened_file(&file, &dir.root().join("lastfm.env")).unwrap_or(true)
            {
                return Err(io("copy", &config)(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "config.toml must be a regular file distinct from lastfm.env",
                )));
            }
            if meta.len() > 0 {
                let mut text = Vec::new();
                std::io::Read::read_to_end(&mut file, &mut text).map_err(io("read", &config))?;
                let copy = into.join("config.toml");
                write_synced(&copy, &text)?;
                let digest = sha256_file(&copy).map_err(|e| BackupError::Copy("config.toml", e))?;
                digests.insert("config.toml".to_owned(), digest);
                files.push("config.toml".to_owned());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(io("read", &config)(error)),
    }
    let canonical_from = resolved(dir.root());
    let manifest = Manifest {
        format: "ritornel-backup".to_owned(),
        version: MANIFEST_VERSION,
        taken_at: crate::logs::utc(at_ms),
        taken_at_ms: Some(at_ms),
        reason: reason.as_str().to_owned(),
        server_version: env!("RITORNEL_VERSION_DISPLAY").to_owned(),
        server_id: about.server_id,
        library_id: about.library_id,
        schemas: Some(ManifestSchemas {
            server: about.server_schema,
            library: about.library_schema,
            catalog: (reason == BackupReason::OnDemand && about.library_schema.is_some())
                .then_some(ritornel_engine::CATALOG_VERSION),
            resolver: (reason == BackupReason::OnDemand && about.library_schema.is_some())
                .then_some(ritornel_engine::RESOLVER_VERSION),
            normalizer: (reason == BackupReason::OnDemand && about.library_schema.is_some())
                .then_some(ritornel_engine::NORMALIZER_VERSION),
            extractor: (reason == BackupReason::OnDemand && about.library_schema.is_some())
                .then_some(ritornel_engine::EXTRACTOR_VERSION),
        }),
        files: Some(files),
        digests: Some(digests),
        from: Some(dir.root().to_path_buf()),
        canonical_from: Some(canonical_from),
    };
    let manifest_path = into.join("backup.json");
    let text = serde_json::to_string_pretty(&manifest)
        .map_err(|error| io("encode", &manifest_path)(std::io::Error::other(error)))?;
    write_synced(&manifest_path, text.as_bytes())?;
    let mut readme = readme(dir.root(), about, reason);
    if unbound {
        readme.push_str(UNBOUND);
    }
    if held {
        readme.push_str(HELD);
    }
    readme.push_str(OMIT_CREDENTIALS);
    write_synced(&into.join("README.txt"), readme.as_bytes())
}

fn validate_backup_dir(
    subdir: &crate::platform::OpenedSubdir,
    expected_from: Option<&Path>,
) -> Result<(Manifest, BTreeSet<String>, Vec<String>), String> {
    let m = read_manifest_json(subdir)?;
    if m.format != "ritornel-backup" {
        return Err("backup.json does not identify a ritornel-backup".to_owned());
    }
    if m.version != MANIFEST_VERSION {
        return Err("unsupported backup manifest version".to_owned());
    }
    if m.reason != BackupReason::OnDemand.as_str() {
        return Err("restore supports durable-only on_demand backups only".to_owned());
    }
    if let Some(ours) = expected_from {
        let (_, from) = taken_from_manifest(&m)?;
        if !same_dir(&from, ours) {
            return Err("backup comes from a different data directory".to_owned());
        }
    }
    let files = m
        .files
        .as_deref()
        .ok_or_else(|| "backup.json is missing files inventory".to_owned())?;
    let mut set = BTreeSet::new();
    for f in files {
        if !matches!(f.as_str(), "server.db" | "library.db" | "config.toml")
            || !set.insert(f.as_str())
        {
            return Err("invalid or incomplete files inventory in backup.json".to_owned());
        }
    }
    if !set.contains("server.db") {
        return Err("invalid or incomplete files inventory in backup.json".to_owned());
    }
    let actual = subdir
        .list_regular_files()
        .map_err(|_| "backup directory has missing, non-regular, or undeclared files".to_owned())?;
    let seen: BTreeSet<&str> = actual.iter().map(String::as_str).collect();
    if actual
        .iter()
        .any(|n| n != "backup.json" && n != "README.txt" && !set.contains(n.as_str()))
        || !seen.contains("backup.json")
        || !set.iter().all(|f| seen.contains(*f))
    {
        return Err("backup directory has missing, non-regular, or undeclared files".to_owned());
    }
    let Some(digests) = m.digests.as_ref() else {
        return Err("backup.json has missing or invalid SHA-256 digests".to_owned());
    };
    if digests.len() != set.len()
        || !set.iter().all(|name| {
            digests
                .get(*name)
                .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        })
    {
        return Err("backup.json has missing or invalid SHA-256 digests".to_owned());
    }
    let declared = set.into_iter().map(str::to_owned).collect();
    Ok((m, declared, actual))
}

/// Prunes older on-demand backups in `place` owned by `data_dir`, keeping the
/// `keep` newest. Refuses folders lacking [`OWNER_FILE`], owned by another data
/// directory, or whose owner cannot be verified, and never removes sibling
/// files, partial folders, or backups belonging to another data directory.
pub(crate) fn prune(
    place: &Path,
    data_dir: &Path,
    keep: usize,
    exclude: Option<&Path>,
) -> Result<usize, BackupError> {
    let ours = resolved(data_dir);
    let excluded = exclude.map(resolved);
    match owner(place)? {
        Owner::Named(owner) if same_dir(&owner, &ours) => {}
        Owner::Named(owner) => return Err(foreign(place, owner, &ours)),
        Owner::Inferred(_) => return Err(unclear(place, format!("missing {OWNER_FILE}"))),
        Owner::Unknown => return Ok(0),
    }
    let mut saw_excluded = false;
    let mut candidates = Vec::new();
    for entry in std::fs::read_dir(place).map_err(io("list", place))? {
        let entry = entry.map_err(io("list", place))?;
        let path = entry.path();
        let name = entry.file_name();
        let Some(name_str) = name.to_str().filter(|s| s.starts_with("ritornel-backup-")) else {
            continue;
        };
        if excluded.as_ref().is_some_and(|ex| same_dir(&path, ex)) {
            saw_excluded = true;
            continue;
        }
        let Ok(subdir) = open_subdir_no_follow(place, name_str) else {
            continue;
        };
        let Ok((manifest, _, files)) = validate_backup_dir(&subdir, Some(&ours)) else {
            continue;
        };
        let Some(at_ms) = manifest.taken_at_ms else {
            continue;
        };
        candidates.push((at_ms, name_str.to_owned(), subdir, files));
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let keep_others = if saw_excluded {
        keep.saturating_sub(1)
    } else {
        keep
    };
    let mut deleted = 0;
    for (_, old_name, subdir, files) in candidates.into_iter().skip(keep_others) {
        let old_path = place.join(&old_name);
        subdir
            .remove_verified(place, &old_name, &files, Some("backup.json"))
            .map_err(io("prune", &old_path))?;
        deleted += 1;
    }
    if deleted > 0 {
        sync_dir(place).map_err(io("sync", place))?;
    }
    Ok(deleted)
}

fn restore_lock_tag(data_dir: &Path) -> Option<(PathBuf, String)> {
    let (parent, name) = data_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .zip(data_dir.file_name())?;
    let tag: String = blake3::hash(resolved(parent).join(name).to_string_lossy().as_bytes())
        .to_hex()
        .chars()
        .take(12)
        .collect();
    Some((parent.to_path_buf(), tag))
}

#[cfg(test)]
fn restore_lock_path(data_dir: &Path) -> Option<PathBuf> {
    let (parent, tag) = restore_lock_tag(data_dir)?;
    Some(parent.join(format!(".ritornel-restore-{tag}.lock")))
}

fn acquire_restore_lock(data_dir: &Path) -> Result<Option<(std::fs::File, String)>, crate::Error> {
    let Some((parent, tag)) = restore_lock_tag(data_dir) else {
        return Ok(None);
    };
    let lock_path = parent.join(format!(".ritornel-restore-{tag}.lock"));
    let file = open_lock_file_no_follow(&lock_path).map_err(io_error("lock", &lock_path))?;
    if !take_lock(&file).map_err(io_error("lock", &lock_path))? {
        return Err(crate::Error::InUse {
            dir: data_dir.to_owned(),
            pid: None,
            endpoint: None,
        });
    }
    Ok(Some((file, tag)))
}

fn is_restore_temp_file(name: &str) -> bool {
    matches!(
        name,
        "server.db"
            | "server.db-wal"
            | "server.db-shm"
            | "server.db-journal"
            | "library.db"
            | "library.db-wal"
            | "library.db-shm"
            | "library.db-journal"
            | "rebuild.db"
            | "rebuild.db-wal"
            | "rebuild.db-shm"
            | "rebuild.db-journal"
            | "config.toml"
    )
}

fn remove_restore_staging_dir(parent: &Path, stage_name: &str) -> Result<(), crate::Error> {
    let subdir = match open_subdir_no_follow(parent, stage_name) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io_error("inspect", &parent.join(stage_name))(e)),
    };
    let files = subdir
        .list_regular_files()
        .map_err(io_error("list", &parent.join(stage_name)))?;
    if !files.iter().all(|f| is_restore_temp_file(f)) {
        return Err(crate::Error::Restore(format!(
            "staging directory {} contains unexpected entries",
            parent.join(stage_name).display()
        )));
    }
    subdir
        .remove_verified(parent, stage_name, &files, None)
        .map_err(io_error("remove", &parent.join(stage_name)))
}

fn check_empty_target(data_dir: &Path) -> Result<(), crate::Error> {
    match std::fs::symlink_metadata(data_dir) {
        Ok(m) if !m.is_dir() => Err(crate::Error::Restore(format!(
            "{} is not a directory",
            data_dir.display()
        ))),
        Ok(_)
            if std::fs::read_dir(data_dir)
                .map_err(io_error("read", data_dir))?
                .next()
                .is_some() =>
        {
            Err(crate::Error::Restore(format!(
                "target {} is not empty",
                data_dir.display()
            )))
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_error("inspect", data_dir)(e)),
    }
}

fn verify_restore_manifest(
    backup: &crate::platform::OpenedSubdir,
) -> Result<(BTreeSet<String>, BTreeMap<String, String>), crate::Error> {
    let bad = |msg: &str| crate::Error::Restore(msg.to_owned());
    let (m, declared, _) = validate_backup_dir(backup, None).map_err(|e| bad(&e))?;
    let schemas = m
        .schemas
        .ok_or_else(|| bad("backup.json is missing schemas"))?;
    if schemas.server != Some(ritornel_engine::SERVER_SCHEMA_VERSION) {
        return Err(bad(
            "backup server schema version does not match this build",
        ));
    }
    if declared.contains("library.db") {
        if schemas.library != Some(ritornel_engine::LIBRARY_SCHEMA_VERSION) {
            return Err(bad(
                "backup library schema version does not match this build",
            ));
        }
        if schemas.catalog != Some(ritornel_engine::CATALOG_VERSION)
            || schemas.resolver != Some(ritornel_engine::RESOLVER_VERSION)
            || schemas.normalizer != Some(ritornel_engine::NORMALIZER_VERSION)
            || schemas.extractor != Some(ritornel_engine::EXTRACTOR_VERSION)
        {
            return Err(bad(
                "backup library format versions do not match this build",
            ));
        }
    }
    Ok((declared, m.digests.unwrap_or_default()))
}

fn stage_verified_file(
    backup: &crate::platform::OpenedSubdir,
    dest: &Path,
    digests: &BTreeMap<String, String>,
    name: &str,
) -> Result<(), crate::Error> {
    let bad = |msg: &str| crate::Error::Restore(msg.to_owned());
    let expected = digests
        .get(name)
        .ok_or_else(|| bad(&format!("backup.json missing digest for {name}")))?;
    backup
        .copy_verified_file(name, dest)
        .map_err(io_error("stage", dest))?;
    if sha256_file(dest)?.as_str() != expected {
        return Err(bad(&format!("SHA-256 mismatch for {name}")));
    }
    Ok(())
}

/// Atomically restores a durable-only on-demand backup (`backup_dir`) into an
/// empty or absent `data_dir`, verifying `backup.json` schemas and staged
/// SHA-256 digests, rebuilding all derived library projections, setting `0600`
/// permissions, and warning loudly when Last.fm API credentials are missing.
pub(crate) fn restore(
    backup_dir: &Path,
    data_flag: Option<&Path>,
    env: crate::Env<'_>,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<(), crate::Error> {
    let bad = |msg: &str| crate::Error::Restore(msg.to_owned());
    let backup_abs = std::path::absolute(backup_dir).map_err(io_error("resolve", backup_dir))?;
    if backup_abs
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".partial"))
    {
        return Err(bad("backup is incomplete (.partial directory)"));
    }
    let data_dir = crate::data_dir::resolve(data_flag, env)?;
    if is_inside(&data_dir, &backup_abs) {
        return Err(bad("cannot restore a backup into itself"));
    }
    let parent = data_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty() && p.is_dir())
        .ok_or_else(|| bad("target data directory has no existing parent"))?;
    let backup_handle = open_root_subdir(&backup_abs).map_err(io_error("open", &backup_abs))?;
    let (declared, digests) = verify_restore_manifest(&backup_handle)?;
    let (_lock, tag) = acquire_restore_lock(&data_dir)?
        .ok_or_else(|| bad("invalid target data directory path"))?;
    check_empty_target(&data_dir)?;

    let stage_name = format!(".ritornel-restore-{tag}.partial");
    remove_restore_staging_dir(parent, &stage_name)?;
    struct StagingGuard<'a> {
        parent: &'a Path,
        name: Option<String>,
    }
    impl Drop for StagingGuard<'_> {
        fn drop(&mut self) {
            if let Some(name) = self.name.take() {
                let _ = remove_restore_staging_dir(self.parent, &name);
            }
        }
    }
    let staging_path = parent.join(&stage_name);
    create_new_private_dir(&staging_path).map_err(io_error("create", &staging_path))?;
    let mut staging_guard = StagingGuard {
        parent,
        name: Some(stage_name),
    };
    copy_dir_security(&data_dir, &staging_path).map_err(io_error("secure", &staging_path))?;
    let staged_server = staging_path.join("server.db");
    stage_verified_file(&backup_handle, &staged_server, &digests, "server.db")?;
    verify_server_database(&staged_server)?;

    if declared.contains("library.db") {
        let staged_library = staging_path.join("library.db");
        stage_verified_file(&backup_handle, &staged_library, &digests, "library.db")?;
        restore_library_database(&staged_library, &staging_path).map_err(crate::Error::Library)?;
    }
    if declared.contains("config.toml") {
        stage_verified_file(
            &backup_handle,
            &staging_path.join("config.toml"),
            &digests,
            "config.toml",
        )?;
    }

    sync_dir(&staging_path).map_err(io_error("sync", &staging_path))?;
    replace_empty_dir(&staging_path, &data_dir).map_err(io_error("publish", &data_dir))?;
    staging_guard.name = None;
    sync_dir(parent).map_err(io_error("sync", parent))?;

    #[cfg(feature = "lastfm")]
    if has_service_session(&data_dir.join("server.db"), "lastfm")? {
        let issue = match ritornel_lastfm::ApiCredentials::find(
            |k| env(k)?.into_string().ok(),
            &data_dir,
        ) {
            Ok(Some(_)) => None,
            Ok(None) => Some("missing credentials".to_owned()),
            Err(error) => Some(error.to_string()),
        };
        if let Some(issue) = issue {
            let _ = writeln!(err, "{MISSING_LASTFM_CREDENTIALS_WARNING} ({issue})");
        }
    }
    #[cfg(not(feature = "lastfm"))]
    let _ = err;
    writeln!(out, "restored {}", data_dir.display()).map_err(crate::Error::Output)
}

/// Whether there is a file with something in it at `path`. One whose
/// details cannot be read is an error, never taken for one that is not
/// there.
fn present(path: &Path) -> Result<bool, BackupError> {
    match std::fs::metadata(path) {
        Ok(file) => Ok(file.len() > 0),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io("read", path)(error)),
    }
}

/// Writes a new file that only its owner may open, and syncs it.
fn write_synced(path: &Path, bytes: &[u8]) -> Result<(), BackupError> {
    use std::io::Write;
    create_private_file(path)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .map_err(io("write", path))
}

#[cfg(test)]
#[path = "backup_tests.rs"]
mod tests;
