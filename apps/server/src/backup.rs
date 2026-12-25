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
//! Each database is copied whole with `VACUUM INTO` on a connection of its
//! own, beside the writer, so the server goes on playing and recording
//! while it is taken. The two are copied one after the other, not at one
//! moment: a listen open in the copy of `server.db` may already be in the
//! copy of `library.db`, which keeps its own and records the other as a
//! conflict when the listen is delivered after a restore. A write to both,
//! such as a root that `sources.add` writes to `server.db` and then to
//! `library.db`, is never half in a backup: every such write holds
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
use ritornel_engine::backup::{
    Database, MigrationState, OnlineLibraryBackup, Pending, copy_database, copy_durable_server,
    copy_online_library, hold_sending, pending_migrations, recorded_id, recorded_schema,
    recorded_server_identities, sha256_file, unbind_scrobbling,
};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::data_dir::DataDir;
use crate::error::io_error;
#[cfg(test)]
use crate::platform::open_root_subdir;
use crate::platform::{
    OpenedSubdir, close_to_others, create_new_private_dir, create_private_dir, create_private_file,
    is_non_dir_or_link_error, no_hard_links, open_subdir_no_follow, plain_path,
    read_regular_in_dir, rename_dir, rename_new_file, same_opened_file, sync_dir,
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
fn readme(from: &Path, about: About) -> String {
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
    format!(
        "\
A backup of a Ritornel server, taken by the server itself, of the data
directory

  {from}
{ids}
server.db and library.db are whole SQLite databases, each a consistent copy
of that database as it was when its own copy began: server.db first, then
library.db. The two can differ by what happened in between: a listen still
being heard in server.db may have ended, and reached your history, by the
time library.db was copied. Restored, the history in library.db is kept as
it is, and the copy of that listen in server.db is set aside. backup.json
says when the backup was taken, why, and what each file is.

To restore it, stop the server, and put server.db, library.db and, if it is
here, config.toml into an empty data directory, such as the one above. Then
start the server on that directory. Keep server.db and library.db together:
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

/// What the README always explains about credentials.
const OMIT_CREDENTIALS: &str = "
Last.fm API credentials (RITORNEL_LASTFM_API_KEY, RITORNEL_LASTFM_API_SECRET,
and lastfm.env) and the Discogs token (RITORNEL_DISCOGS_TOKEN, or
discogs.token) are never written into backups. If you used Last.fm
scrobbling or history import, set RITORNEL_LASTFM_API_KEY and
RITORNEL_LASTFM_API_SECRET or place lastfm.env in the restored data
directory before starting the server. Do the same for the Discogs token.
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
    /// Catalog projection or history rebuild is still settling.
    Settling,
    /// A file could not be written.
    Io {
        doing: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
    /// A database could not be copied.
    Copy(&'static str, ritornel_engine::Error),
    /// A reason this server does not know, which no backup is written for.
    UnknownReason(String),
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
            Self::Settling => f.write_str(
                "library catalog projection or history rebuild is settling; retry shortly",
            ),
            Self::Io {
                doing,
                path,
                source,
            } => write!(f, "cannot {doing} {}: {source}", path.display()),
            Self::Copy(file, error) => write!(f, "cannot copy {file}: {error}"),
            Self::UnknownReason(word) => write!(f, "no backup is written for the reason {word}"),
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

    /// A paired writer holds the shared lock, so only a backup would block.
    #[cfg(test)]
    pub(crate) fn paired_write_in_progress(&self) -> bool {
        let shared = self.both.try_read().is_ok();
        shared && self.both.try_write().is_err()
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
        // What the backup holds, as its manifest says, and not what the
        // caller read before it began: a library may have been made since.
        let (taken, held) = {
            let _both = self.both.write().unwrap_or_else(PoisonError::into_inner);
            to_place(dir, place, at_ms, reason, about)?
        };
        if taken.reason == BackupReason::OnDemand
            && let Err(error) = prune(place, dir.root(), held, DEFAULT_KEEP, Some(&taken.path))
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
) -> Result<(Taken, About), BackupError> {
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
        let (at_ms, from, _) = taken_from(&path)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackupIdentity {
    server_id: Id,
    // Require the key: only an explicit null identifies a backup without a library.
    #[serde(deserialize_with = "Option::deserialize")]
    library_id: Option<Id>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Manifest {
    // Older manifests can still identify their source path without both IDs.
    #[serde(flatten)]
    identity: Option<BackupIdentity>,
    format: String,
    version: u32,
    taken_at_ms: Option<i64>,
    reason: String,
    includes_derived_tables: Option<bool>,
    files: Option<Vec<String>>,
    digests: Option<BTreeMap<String, String>>,
    from: Option<String>,
    canonical_from: Option<String>,
}

/// When the backup in `folder` was taken, from which data directory, and
/// why, as its `backup.json` says.
fn taken_from(folder: &Path) -> Result<(i64, PathBuf, BackupReason), String> {
    let bytes = read_regular_in_dir(folder, "backup.json", 1_048_576)
        .map_err(|error| format!("cannot read backup.json: {error}"))?;
    let m: Manifest = serde_json::from_slice(&bytes)
        .map_err(|error| format!("backup.json is not JSON: {error}"))?;
    let at_ms = m
        .taken_at_ms
        .ok_or("backup.json does not say when it was taken")?;
    let from = m
        .canonical_from
        .or(m.from)
        .map(PathBuf::from)
        .filter(|from| from.is_absolute())
        .ok_or("backup.json does not name the data directory it was taken from")?;
    Ok((at_ms, from, BackupReason::parse(&m.reason)))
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
                    MigrationState::read(&dir.server_db(), &dir.library_db())
                        .inspect_err(|error| {
                            warn!(%error, "could not save migration snapshot reuse state");
                        })
                        .ok()
                }),
                server_target: ritornel_engine::SERVER_SCHEMA_VERSION,
                library_target: ritornel_engine::LIBRARY_SCHEMA_VERSION,
                path: taken.path,
                at_ms: taken.at_ms,
                in_place: place.is_some() && failed.is_none(),
                failed,
            };
            if let Err(error) = backup.save(dir, &marker) {
                warn!(
                    %error,
                    path = %marker.display(),
                    "could not record the completed migration snapshot for reuse"
                );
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
            && taken_from(&self.path).is_ok_and(|(at, from, reason)| {
                at == self.at_ms
                    && reason == BackupReason::BeforeMigration
                    && same_dir(&from, &resolved(dir.root()))
            })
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
        match to_place(dir, place, at_ms, reason.clone(), about) {
            Ok((taken, _)) => {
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
    let (kept, _) =
        write(dir, &rollback, at_ms, reason, about).map_err(|error| crate::Error::Io {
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
/// changed. A folder reached by another name that resolves to itself, as
/// macOS's data volume (`/System/Volumes/Data`) holds every folder again, is
/// known by what it is: `root` itself, or any of the folders `path` is in.
pub(crate) fn is_inside(path: &Path, root: &Path) -> bool {
    let path = resolved(path);
    path.starts_with(resolved(root))
        || path
            .ancestors()
            .any(|folder| crate::platform::same_folder(folder, root).unwrap_or(false))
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
) -> Result<(Taken, About), BackupError> {
    // The place is never made: a folder on a disk that is not connected
    // would be made on the disk that holds the data.
    if !place.is_dir() {
        return Err(BackupError::Missing(place.to_owned()));
    }
    // Only a reason this server knows is written, in the name and the
    // manifest, as it is read back.
    let suffix = match &reason {
        BackupReason::OnDemand => "",
        BackupReason::BeforeMigration => "-before-migration",
        BackupReason::Unrecognized(word) => return Err(BackupError::UnknownReason(word.clone())),
    };
    let (name, partial) =
        reserve_named(place, &format!("ritornel-backup-{}{suffix}", stamp(at_ms)))?;
    let about = fill(dir, &partial, at_ms, &reason, about).inspect_err(|_| {
        // What was written of it is no backup.
        let _ = std::fs::remove_dir_all(&partial);
    })?;
    let taken = Taken {
        path: publish(&partial, place, &name)?,
        at_ms,
        reason,
    };
    Ok((taken, about))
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
    reason: &BackupReason,
    mut about: About,
) -> Result<About, BackupError> {
    let mut files = Vec::new();
    let mut digests = BTreeMap::new();
    let (mut held, mut unbound, mut omitted_config) = (false, false, false);
    let (mut derived_schema, mut snapshot_normalizer) = (None, None);
    for (name, source) in [
        ("server.db", dir.server_db()),
        ("library.db", dir.library_db()),
    ] {
        if *reason == BackupReason::OnDemand && name == "library.db" && about.library_id.is_none() {
            continue;
        }
        // A server that holds no library has an empty file, or none. A
        // backup of a server that knows itself is none without server.db,
        // which holds who it is, and of one that holds a library none
        // without library.db.
        if !present(&source)? {
            if (name == "server.db" && about.server_id.is_some())
                || (name == "library.db" && about.library_id.is_some())
            {
                return Err(io("copy", &source)(std::io::ErrorKind::NotFound.into()));
            }
            continue;
        }
        let copy = into.join(name);
        let copy_err = |error| BackupError::Copy(name, error);
        let bad_copy = |msg| copy_err(ritornel_engine::Error::Invalid(msg));
        if *reason == BackupReason::OnDemand {
            if name == "library.db" {
                // Put back, it holds plays Last.fm may have taken since.
                let OnlineLibraryBackup::Copied(h, ds, nv) =
                    copy_online_library(&source, &copy, at_ms).map_err(copy_err)?
                else {
                    return Err(BackupError::Settling);
                };
                (held, derived_schema, snapshot_normalizer) = (h, Some(ds), Some(nv));
                let id = recorded_id(&copy, Database::Library)
                    .map_err(copy_err)?
                    .ok_or_else(|| bad_copy("missing library identity"))?;
                if about.library_id.is_some_and(|exp| exp != id) {
                    return Err(bad_copy("library identity mismatch"));
                }
                about.library_id = Some(id);
            } else {
                // Put back, it scrobbles nothing until the owner says so: the
                // server it was taken from may still be scrobbling.
                unbound = copy_durable_server(&source, &copy).map_err(copy_err)?;
                let (srv_id, srv_lib) = recorded_server_identities(&copy)
                    .map_err(copy_err)?
                    .ok_or_else(|| bad_copy("missing server_identity row"))?;
                if about.server_id.is_some_and(|exp| exp != srv_id) {
                    return Err(bad_copy("server identity mismatch"));
                }
                about.server_id = Some(srv_id);
                if let Some(exp) = about.library_id
                    && srv_lib != Some(exp)
                {
                    return Err(bad_copy("library identity mismatch"));
                }
                about.library_id = srv_lib;
            }
            let schema = recorded_schema(&copy)
                .map_err(copy_err)?
                .ok_or_else(|| bad_copy("missing migration ledger"))?;
            if name == "library.db" {
                about.library_schema = Some(schema);
            } else {
                about.server_schema = Some(schema);
            }
        } else {
            copy_database(&source, &copy).map_err(copy_err)?;
            if name == "library.db" {
                // Put back, it holds plays Last.fm may have taken since.
                held = hold_sending(&copy, at_ms).map_err(copy_err)?;
            } else {
                // Put back, it scrobbles nothing until the owner says so: the
                // server it was taken from may still be scrobbling.
                unbound = unbind_scrobbling(&copy).map_err(copy_err)?;
            }
        }
        // SQLite makes a file anyone may read, and server.db holds this
        // server's signing key.
        close_to_others(&copy).map_err(io("close", &copy))?;
        digests.insert(name.to_owned(), sha256_file(&copy).map_err(copy_err)?);
        files.push(name.to_owned());
    }
    let config = dir.config_toml();
    let lfm_env = dir.root().join("lastfm.env");
    // Non-hostile local threat model: plain File::open + is_file() + same_opened_file
    // checks against lastfm.env on the single opened handle (no O_NONBLOCK wrapper).
    match std::fs::File::open(&config) {
        Ok(file) => {
            use std::io::Read as _;
            if !file.metadata().map_err(io("inspect", &config))?.is_file()
                || same_opened_file(&file, &lfm_env).unwrap_or(true)
            {
                return Err(io("copy", &config)(std::io::Error::other(
                    "config.toml aliases lastfm.env or is not a file",
                )));
            }
            let mut raw = Vec::new();
            file.take(1_048_577)
                .read_to_end(&mut raw)
                .map_err(io("read", &config))?;
            // Read and written again so the copy is the owner's alone (or omitted
            // with a README notice) if oversized, invalid, or mentioning Last.fm keys.
            let checked = (raw.len() <= 1_048_576)
                .then_some(raw.as_slice())
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .and_then(|text| crate::config::allows_backup_copy(dir.root(), text));
            match checked {
                None => omitted_config = true,
                Some(false) => {}
                Some(true) => {
                    let copy = into.join("config.toml");
                    write_synced(&copy, &raw)?;
                    digests.insert(
                        "config.toml".into(),
                        sha256_file(&copy).map_err(|e| BackupError::Copy("config.toml", e))?,
                    );
                    files.push("config.toml".into());
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(io("read", &config)(error)),
    }
    let mut schemas = serde_json::json!({
        "server": about.server_schema,
        "library": about.library_schema,
        "derivedSchema": derived_schema,
        "normalizer": snapshot_normalizer,
        "producer": (*reason == BackupReason::OnDemand && about.library_schema.is_some()).then(|| {
            serde_json::json!({
                "catalog": ritornel_engine::CATALOG_VERSION,
                "resolver": ritornel_engine::RESOLVER_VERSION,
                "normalizer": ritornel_engine::NORMALIZER_VERSION,
                "extractor": ritornel_engine::EXTRACTOR_VERSION,
            })
        }),
    });
    if let Some(map) = schemas.as_object_mut() {
        map.retain(|_, v| !v.is_null());
    }
    let mut manifest = serde_json::json!({
        "format": "ritornel-backup",
        "version": MANIFEST_VERSION,
        "takenAt": crate::logs::utc(at_ms),
        "takenAtMs": at_ms,
        "reason": reason.as_str(),
        "serverVersion": env!("RITORNEL_VERSION_DISPLAY"),
        "serverId": about.server_id,
        "libraryId": about.library_id,
        "includesDerivedTables": true,
        "schemas": schemas,
        "files": files,
        "digests": digests,
        "from": dir.root().display().to_string(),
    });
    if let Some(canon) = resolved(dir.root()).to_str()
        && let Some(obj) = manifest.as_object_mut()
    {
        obj.insert("canonicalFrom".into(), canon.into());
    }
    let text = serde_json::to_string_pretty(&manifest)
        .map_err(|e| io("encode", &into.join("backup.json"))(std::io::Error::other(e)))?;
    write_synced(&into.join("backup.json"), text.as_bytes())?;
    let mut readme = readme(dir.root(), about);
    if unbound {
        readme.push_str(UNBOUND);
    }
    if held {
        readme.push_str(HELD);
    }
    if omitted_config {
        readme.push_str(
            "\nconfig.toml was omitted because it is invalid, oversized, \
             or mentions Last.fm credential assignments.\n",
        );
    }
    readme.push_str(OMIT_CREDENTIALS);
    write_synced(&into.join("README.txt"), readme.as_bytes())?;
    Ok(about)
}

fn skip_invalid<T>(res: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match res {
        Ok(v) => Ok(Some(v)),
        Err(e) if is_non_dir_or_link_error(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

fn is_os_metadata_file(name: &str) -> bool {
    name.eq_ignore_ascii_case(".DS_Store")
        || name.eq_ignore_ascii_case("Thumbs.db")
        || name.eq_ignore_ascii_case("desktop.ini")
}

fn validate_backup_dir(
    subdir: &OpenedSubdir,
    expected_from: &Path,
    about: About,
    name: &str,
) -> std::io::Result<Option<(Manifest, Vec<String>)>> {
    let Some(m) = skip_invalid(subdir.read_regular_file("backup.json", 1_048_576))?
        .and_then(|raw| serde_json::from_slice::<Manifest>(&raw).ok())
    else {
        return Ok(None);
    };
    let (Some(at_ms), Some(files), Some(digests)) =
        (m.taken_at_ms, m.files.as_deref(), m.digests.as_ref())
    else {
        return Ok(None);
    };
    let base = format!("ritornel-backup-{}", stamp(at_ms));
    let name_ok = name == base
        || name
            .strip_prefix(&base)
            .and_then(|s| s.strip_prefix('-'))
            .is_some_and(|s| {
                s.parse::<u32>()
                    .is_ok_and(|n| (2..=SAME_SECOND).contains(&n) && n.to_string() == s)
            });
    if !name_ok
        || !m.identity.is_some_and(|id| {
            Some(id.server_id) == about.server_id && id.library_id == about.library_id
        })
        || m.format != "ritornel-backup"
        || m.version != MANIFEST_VERSION
        || m.reason != BackupReason::OnDemand.as_str()
        || m.includes_derived_tables != Some(true)
        || m.canonical_from.as_deref().map(Path::new) != Some(expected_from)
    {
        return Ok(None);
    }
    let set: BTreeSet<&str> = files.iter().map(String::as_str).collect();
    let hex64 = |h: &String| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit());
    let valid = set.len() == files.len()
        && set.contains("server.db")
        && digests.len() == set.len()
        && set.iter().all(|n| {
            matches!(*n, "server.db" | "library.db" | "config.toml")
                && digests.get(*n).is_some_and(hex64)
        });
    if !valid {
        return Ok(None);
    }
    let Some(actual) = skip_invalid(subdir.list_regular_files())? else {
        return Ok(None);
    };
    let mut required = set;
    required.insert("backup.json");
    required.insert("README.txt");
    let complete = (actual.iter().map(String::as_str))
        .filter(|name| !is_os_metadata_file(name))
        .eq(required);
    Ok(complete.then_some((m, actual)))
}

/// Keeps the `keep` newest on-demand backups of this server and library.
/// Refuses folders lacking [`OWNER_FILE`], owned by another data
/// directory, or whose owner cannot be verified, and never removes sibling
/// files, unrelated directories, partial/corrupt folders, or foreign backups.
fn prune(
    place: &Path,
    data_dir: &Path,
    about: About,
    keep: usize,
    exclude: Option<&Path>,
) -> Result<usize, BackupError> {
    // Non-hostile local threat model: owner(place) is path-based with O(1) subdir handle closing,
    // and prune validates manifest + 64-hex digests + validated regular-file inventory
    // (allowing benign OS metadata files; re-hashing happens at restore).
    let (ours, excluded) = (resolved(data_dir), exclude.map(resolved));
    match owner(place)? {
        Owner::Named(owner) if same_dir(&owner, &ours) => {}
        Owner::Named(owner) => return Err(foreign(place, owner, &ours)),
        Owner::Inferred(_) => return Err(unclear(place, format!("missing {OWNER_FILE}"))),
        Owner::Unknown => return Ok(0),
    }
    let (mut saw_excluded, mut candidates) = (false, Vec::new());
    for entry in std::fs::read_dir(place).map_err(io("list", place))? {
        let entry = entry.map_err(io("list", place))?;
        let raw_name = entry.file_name();
        let Some(name_str) = raw_name
            .to_str()
            .filter(|s| s.starts_with("ritornel-backup-"))
        else {
            continue;
        };
        let entry_path = entry.path();
        if let Some(subdir) = skip_invalid(open_subdir_no_follow(place, name_str))
            .map_err(io("inspect", &entry_path))?
            && let Some((m, files)) = validate_backup_dir(&subdir, &ours, about, name_str)
                .map_err(io("inspect", &entry_path))?
            && let Some(at_ms) = m.taken_at_ms
        {
            if excluded
                .as_ref()
                .is_some_and(|ex| same_dir(&entry_path, ex))
            {
                saw_excluded = true;
                continue;
            }
            candidates.push((at_ms, name_str.to_owned(), subdir.identity(), files));
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let keep_others = keep.saturating_sub(usize::from(saw_excluded));
    let mut deleted = 0;
    for (old_at_ms, old_name, old_id, files) in candidates.into_iter().skip(keep_others) {
        let path = place.join(&old_name);
        let subdir = open_subdir_no_follow(place, &old_name).map_err(io("prune", &path))?;
        let v =
            validate_backup_dir(&subdir, &ours, about, &old_name).map_err(io("prune", &path))?;
        if subdir.identity() != old_id
            || !v.is_some_and(|(m, cur)| m.taken_at_ms == Some(old_at_ms) && cur == files)
        {
            return Err(io("prune", &path)(std::io::Error::other("backup changed")));
        }
        subdir
            .remove_verified(place, &old_name, &files)
            .map_err(io("prune", &path))?;
        deleted += 1;
    }
    if deleted > 0 {
        sync_dir(place).map_err(io("sync", place))?;
    }
    Ok(deleted)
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
mod tests {
    use std::sync::Arc;

    use ritornel_engine::{OsEntropy, ServerStore, SystemClock};
    use serde_json::json;

    use super::*;
    use crate::testing::Scratch;
    use ritornel_contract::Id;

    const AT: i64 = 1_763_744_462_123;

    fn data(scratch: &Scratch) -> DataDir {
        let dir = DataDir::prepare(scratch.path().join("data")).unwrap();
        let store = ServerStore::open(&dir.server_db(), Arc::new(SystemClock), Arc::new(OsEntropy))
            .unwrap();
        store.ensure_identity("desk").unwrap();
        dir
    }

    #[test]
    fn retries_replace_missing_or_incomplete_snapshots_and_back_up_a_replaced_database() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let place = elsewhere(&scratch);
        let take = |at_ms| {
            before_migrations(&dir, Some(&place), at_ms, server_pending(), &|_| {})
                .unwrap()
                .taken
                .unwrap()
        };

        let first = take(AT);
        let steps = std::cell::RefCell::new(Vec::new());
        let again = before_migrations(&dir, Some(&place), AT + 1, server_pending(), &|step| {
            steps.borrow_mut().push(step)
        })
        .unwrap();
        assert_eq!(again.taken.as_ref(), Some(&first));
        assert_eq!(steps.into_inner(), [Preparing::Migration]);
        assert_eq!(finished(&place).len(), 1);

        std::fs::remove_dir_all(&first.path).unwrap();
        let replacement = take(AT + 1_000);
        assert_ne!(replacement.path, first.path);
        std::fs::remove_file(replacement.path.join("server.db")).unwrap();
        let complete = take(AT + 2_000);
        assert_ne!(complete.path, replacement.path);

        let other = Scratch::new();
        let other_dir = data(&other);
        std::fs::copy(other_dir.server_db(), dir.server_db()).unwrap();
        let restored = take(AT + 3_000);
        assert_ne!(restored.path, complete.path);
        assert_ne!(
            manifest_of(&complete.path)["serverId"],
            manifest_of(&restored.path)["serverId"]
        );
        assert_eq!(take(AT + 4_000), restored);
    }

    #[test]
    fn a_partial_migration_takes_one_snapshot_of_the_new_starting_schemas() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        with_library(&dir);
        let both: &IsPending = &|_, _| Ok(Some(Pending { from: 1, to: 2 }));
        let library_only: &IsPending =
            &|_, db| Ok((db == Database::Library).then_some(Pending { from: 1, to: 2 }));
        let unplugged = scratch.path().join("unplugged");
        let run =
            |pending| before_migrations(&dir, Some(&unplugged), AT, pending, &|_| {}).unwrap();
        let first = run(both);
        assert!(first.failed.is_some());
        let partial = run(library_only);
        assert_eq!(finished(&dir.backups()).len(), 2);
        let again = run(library_only);
        assert!(again.taken.is_none());
        assert_eq!(again.failed, partial.failed);
        assert_eq!(finished(&dir.backups()).len(), 2);

        std::fs::write(dir.root().join(MIGRATION_BACKUP), b"{").unwrap();
        run(library_only);
        run(library_only);
        assert_eq!(finished(&dir.backups()).len(), 3);
    }

    #[test]
    fn migration_reuse_expires_and_a_library_write_requires_a_new_copy() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        with_library(&dir);
        let place = elsewhere(&scratch);
        let take = |at| {
            before_migrations(&dir, Some(&place), at, server_pending(), &|_| {})
                .unwrap()
                .taken
                .unwrap()
        };
        let first = take(AT);
        assert_eq!(take(AT + REUSE_MS), first);
        // A copy whose manifest names another reason, or one this server
        // does not know, is not taken for one made before migrating: each
        // case edits the copy marked now, and a new one replaces it.
        let why = r#""reason": "before_migration""#;
        let mut marked = first;
        for reason in ["on_demand", "weekly"] {
            let manifest = marked.path.join("backup.json");
            let kept = std::fs::read_to_string(&manifest).unwrap();
            assert!(kept.contains(why), "{reason}");
            let other = kept.replace(why, &format!(r#""reason": "{reason}""#));
            std::fs::write(&manifest, other).unwrap();
            let replaced = take(AT);
            assert_ne!(replaced, marked, "{reason}");
            marked = replaced;
        }
        assert_eq!(take(AT), marked);
        let expired = take(AT + REUSE_MS + 1);
        assert_ne!(expired, marked);
        let earlier = take(AT);
        assert_ne!(earlier, expired);
        rusqlite::Connection::open(dir.library_db())
            .unwrap()
            .execute("UPDATE library_meta SET rev = rev + 1", [])
            .unwrap();
        assert_ne!(take(AT), earlier);
    }

    /// A setting changed in place keeps the row count, row IDs and schema,
    /// and still needs a new copy.
    #[test]
    fn a_setting_changed_in_place_requires_a_new_copy() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let server = rusqlite::Connection::open(dir.server_db()).unwrap();
        server
            .execute(
                "INSERT INTO server_setting (key, value_json) VALUES ('test.setting', '1')",
                [],
            )
            .unwrap();
        let place = elsewhere(&scratch);
        let take = |at| {
            before_migrations(&dir, Some(&place), at, server_pending(), &|_| {})
                .unwrap()
                .taken
                .unwrap()
        };
        let first = take(AT);
        assert_eq!(take(AT + 1), first);
        let changed = server
            .execute(
                "UPDATE server_setting SET value_json = '2' WHERE key = 'test.setting'",
                [],
            )
            .unwrap();
        assert_eq!(changed, 1);
        let updated = take(AT + 2);
        assert_ne!(updated, first);
        let value: String = rusqlite::Connection::open(updated.path.join("server.db"))
            .unwrap()
            .query_row(
                "SELECT value_json FROM server_setting WHERE key = 'test.setting'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(value, "2");
    }

    /// A library that does not open stops the start before old receipts
    /// are swept or the marker of a migration's copy is cleared; one that
    /// opens does both.
    #[tokio::test]
    async fn a_library_that_does_not_open_keeps_receipts_and_marker() {
        const THIRTY_DAYS_MS: i64 = 30 * 24 * 60 * 60 * 1_000;
        let scratch = Scratch::new();
        let dir = data(&scratch);
        with_library(&dir);
        let clock = Arc::new(crate::testing::SetClock::at(AT));
        let start = || async {
            crate::Server::start(
                crate::HeldDir::take(dir.root().to_owned())?,
                crate::Listen::on_port(0),
                clock.clone(),
                Arc::new(OsEntropy),
            )
            .await
        };
        start().await.unwrap().stop().await.unwrap();
        let library = rusqlite::Connection::open(dir.library_db()).unwrap();
        let (trigger, checksum): (String, Vec<u8>) = library
            .query_row(
                "SELECT (SELECT sql FROM sqlite_schema WHERE name = 'schema_migration_no_update'),
                        checksum
                 FROM schema_migration WHERE version = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        library
            .execute_batch(
                "DROP TRIGGER schema_migration_no_update;
                 UPDATE schema_migration SET checksum = zeroblob(32) WHERE version = 1",
            )
            .unwrap();
        let server = rusqlite::Connection::open(dir.server_db()).unwrap();
        server
            .execute(
                "INSERT INTO command_receipt
                 (command_uuid, request_fingerprint, method, result_json, created_at_ms)
                 VALUES (?1, zeroblob(32), 'queue.clear', 'null', ?2)",
                ([1u8; 16], AT - THIRTY_DAYS_MS - 1),
            )
            .unwrap();
        let receipts = || -> i64 {
            server
                .query_row("SELECT count(*) FROM command_receipt", [], |row| row.get(0))
                .unwrap()
        };
        let marker = dir.root().join(MIGRATION_BACKUP);
        std::fs::write(&marker, b"{}").unwrap();
        let started = start().await;
        assert!(
            matches!(
                started,
                Err(crate::Error::Library(
                    ritornel_engine::Error::ChangedMigration { version: 1 }
                ))
            ),
            "{:?}",
            started.err()
        );
        assert_eq!(receipts(), 1);
        assert!(marker.exists());

        library
            .execute(
                "UPDATE schema_migration SET checksum = ?1 WHERE version = 1",
                [checksum],
            )
            .unwrap();
        library.execute_batch(&trigger).unwrap();
        drop(library);
        start().await.unwrap().stop().await.unwrap();
        assert_eq!(receipts(), 0);
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn v1_library_with_lastfm_account_backs_up_migrates_and_restores() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let server =
            ServerStore::open(&dir.server_db(), Arc::new(SystemClock), Arc::new(OsEntropy))
                .unwrap();
        let (identity, _) = server.ensure_identity("desk").unwrap();

        // Build a valid schema-v1 `library.db` (0001_initial only) containing
        // a Last.fm service_account and an `unknown` delivery marked with
        // legacy SEND_AGAIN detail.
        let library_id = Id::from_bytes([0x5a; 16]);
        {
            let mut conn = rusqlite::Connection::open(dir.library_db()).unwrap();
            conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL;")
                .unwrap();
            ritornel_store::migrate::run(
                &mut conn,
                &[ritornel_store::migrate::LIBRARY[0]],
                &ritornel_store::SystemClock,
            )
            .unwrap();
            conn.execute(
                "INSERT INTO server (id, public_uuid, name, created_at_ms, rev)
                 VALUES (1, ?1, 'desk', ?2, 1)",
                (identity.server_id.as_bytes().as_slice(), AT),
            )
            .unwrap();
            conn.execute(
                "INSERT INTO library_meta
                   (id, library_uuid, hub_server_id, hub_epoch, rev,
                    derived_schema_version, normalizer_version, created_at_ms)
                 VALUES (1, ?1, 1, 1, 1, ?2, ?3, ?4)",
                (
                    library_id.as_bytes().as_slice(),
                    ritornel_engine::DERIVED_SCHEMA_VERSION,
                    ritornel_engine::NORMALIZER_VERSION,
                    AT,
                ),
            )
            .unwrap();
            conn.execute(
                "INSERT INTO library_revision (rev, method, committed_at_ms)
                 VALUES (1, 'library.create', ?1)",
                [AT],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO listener (id, public_uuid, name, rev)
                 VALUES (1, ?1, 'listener', 1)",
                [&[0x11u8; 16][..]],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO source
                   (id, public_uuid, kind, name, server_id, created_at_ms, rev, role)
                 VALUES
                   (1, ?1, 'lastfm', 'someone', NULL, ?3, 1, 'items'),
                   (2, ?2, 'master', 'root', 1, ?3, 1, 'root')",
                (&[0x12u8; 16][..], &[0x19u8; 16][..], AT),
            )
            .unwrap();
            conn.execute(
                "INSERT INTO source_item
                   (id, public_uuid, source_id, item_kind, provider_key, first_seen_at_ms, rev)
                 VALUES (1, ?1, 2, 'file', 'track.flac', ?2, 1)",
                (&[0x1au8; 16][..], AT),
            )
            .unwrap();
            conn.execute(
                "INSERT INTO history_endpoint
                   (id, public_uuid, kind, server_id, name, player_uuid, rev)
                 VALUES
                   (1, ?1, 'player', 1, 'desk', ?2, 1),
                   (2, ?3, 'service', NULL, 'someone', NULL, 1)",
                (&[0x13u8; 16][..], &[0x14u8; 16][..], &[0x15u8; 16][..]),
            )
            .unwrap();
            conn.execute(
                "INSERT INTO service_account
                   (public_uuid, service, account_name, listener_id, endpoint_id,
                    source_id, created_at_ms, rev)
                 VALUES (?1, 'lastfm', 'someone', 1, 2, 1, ?2, 1)",
                (&[0x16u8; 16][..], AT),
            )
            .unwrap();
            conn.execute(
                "INSERT INTO history_observation
                   (id, public_uuid, endpoint_id, external_key, kind, source_item_id,
                    listener_id, captured_at_ms, received_at_ms, zone_basis, played_at_ms,
                    ingested_at_revision, record_version, record, rev)
                 VALUES (1, ?1, 1, ?2, 'capture', 1, 1, ?3, ?3, 'none', ?3, 1, 1, '{}', 1)",
                (&[0x17u8; 16][..], &[0x18u8; 16][..], AT),
            )
            .unwrap();
            conn.execute(
                "INSERT INTO history_delivery
                   (observation_id, endpoint_id, state, sent_at_s, artist, title,
                    detail, attempts, next_attempt_at_ms, created_at_ms, updated_at_ms, rev)
                 VALUES (1, 2, 'unknown', ?1, 'Moss Arcade', 'Paper Kites',
                         'an import found that the service does not have it',
                         1, ?2, ?2, ?2, 1)",
                (AT / 1000, AT),
            )
            .unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }
        server.claim_library(library_id).unwrap();
        drop(server);

        let clock = Arc::new(crate::testing::SetClock::at(AT));
        let start = |root: PathBuf| {
            let clock = clock.clone();
            async move {
                crate::Server::start(
                    crate::HeldDir::take(root)?,
                    crate::Listen::on_port(0),
                    clock,
                    Arc::new(OsEntropy),
                )
                .await
            }
        };

        // Starting on the v1 hub must take the pre-migration backup (calling
        // `hold_sending` on the still-v1 copy without touching
        // `history_delivery`) and then migrate the live database to v2 cleanly.
        start(dir.root().to_owned())
            .await
            .unwrap()
            .stop()
            .await
            .unwrap();

        let live = rusqlite::Connection::open(dir.library_db()).unwrap();
        let (schema_v, reason_code): (i64, Option<String>) = live
            .query_row(
                "SELECT (SELECT max(version) FROM schema_migration) AS v, \
                        reason_code FROM history_delivery",
                [],
                |row| Ok((row.get("v")?, row.get("reason_code")?)),
            )
            .unwrap();
        assert_eq!(schema_v, ritornel_engine::LIBRARY_SCHEMA_VERSION);
        assert_eq!(reason_code.as_deref(), Some("send_again"));
        drop(live);

        // Restoring the pre-migration v1 backup copy must migrate cleanly to
        // v2, keep the per-account restore hold active so nothing is sent and
        // `lost_scrobbles` still surfaces the row, and unmark it to
        // `restored_unmarked` when `release_hold` lifts the hold.
        let snapshots = finished(&dir.backups());
        assert_eq!(snapshots.len(), 1, "expected one pre-migration backup");
        let snapshot = &snapshots[0];
        let restored = scratch.path().join("restored");
        std::fs::create_dir(&restored).unwrap();
        std::fs::copy(snapshot.join("server.db"), restored.join("server.db")).unwrap();
        std::fs::copy(snapshot.join("library.db"), restored.join("library.db")).unwrap();

        start(restored.clone()).await.unwrap().stop().await.unwrap();

        let account = Id::from_bytes([0x16u8; 16]);
        let restored_lib = ritornel_engine::LibraryStore::open(
            &restored.join("library.db"),
            identity.server_id,
            clock.clone(),
            Arc::new(OsEntropy),
        )
        .unwrap();
        assert!(
            restored_lib
                .history()
                .held_for_import(account)
                .unwrap()
                .and_then(|h| h.since_ms)
                .is_some(),
            "restored backup must keep stamped restore hold"
        );
        assert!(
            restored_lib
                .history()
                .take_due_deliveries(account, 0, 50)
                .unwrap()
                .is_empty(),
            "held account must not take send_again deliveries"
        );
        assert_eq!(
            restored_lib
                .history()
                .lost_scrobbles(0, Some("someone"), true)
                .unwrap()
                .unknown
                .map(|f| f.count),
            Some(1),
            "held send_again row stays surfaced in lost_scrobbles"
        );
        assert!(
            restored_lib
                .history()
                .release_hold(
                    account,
                    ritornel_source::Span {
                        from_ms: 0,
                        to_ms: i64::MAX,
                    },
                )
                .unwrap()
        );
        drop(restored_lib);

        let restored_db = rusqlite::Connection::open(restored.join("library.db")).unwrap();
        let (restored_v, restored_reason): (i64, Option<String>) = restored_db
            .query_row(
                "SELECT (SELECT max(version) FROM schema_migration) AS v, \
                        reason_code FROM history_delivery",
                [],
                |row| Ok((row.get("v")?, row.get("reason_code")?)),
            )
            .unwrap();
        assert_eq!(restored_v, ritornel_engine::LIBRARY_SCHEMA_VERSION);
        assert_eq!(restored_reason.as_deref(), Some("restored_unmarked"));
    }

    #[test]
    fn a_retry_promotes_a_local_snapshot_when_the_backup_disk_returns() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let place = scratch.path().join("backup-disk");
        let take =
            |at| before_migrations(&dir, Some(&place), at, server_pending(), &|_| {}).unwrap();
        assert!(take(AT).failed.is_some());
        assert!(take(AT + 1).failed.is_some());
        let local = finished(&dir.backups());
        assert_eq!(local.len(), 1);
        std::fs::create_dir(&place).unwrap();
        let promoted = take(AT + 2).taken.unwrap();
        assert_eq!(take(AT + 3).taken, Some(promoted.clone()));
        assert_eq!(finished(&place), [promoted.path]);
        assert_eq!(finished(&dir.backups()), local);
    }

    #[test]
    fn a_marker_that_cannot_be_replaced_does_not_block_migration_after_the_copy() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        std::fs::create_dir(dir.root().join(MIGRATION_BACKUP)).unwrap();
        let steps = std::cell::RefCell::new(Vec::new());
        before_migrations(&dir, None, AT, server_pending(), &|step| {
            steps.borrow_mut().push(step)
        })
        .unwrap();
        assert_eq!(
            steps.into_inner(),
            [Preparing::Backup, Preparing::Migration]
        );
        assert_eq!(finished(&dir.backups()).len(), 1);
    }

    #[test]
    fn unknown_reason_writes_no_backup() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let place = scratch.path().join("elsewhere");
        std::fs::create_dir(&place).unwrap();
        let weekly = BackupReason::parse("weekly");
        let taken = Backups::new(Some(place.clone())).take(&dir, AT, weekly, About::default());
        assert!(matches!(taken, Err(BackupError::UnknownReason(word)) if word == "weekly"));
        assert!(finished(&place).is_empty());
    }

    #[test]
    fn with_no_place_named_nothing_is_written_anywhere() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let backups = Backups::new(None);
        assert!(matches!(
            backups.take(&dir, AT, BackupReason::OnDemand, About::default()),
            Err(BackupError::NoPlace)
        ));
        assert!(!dir.backups().exists());
    }

    #[test]
    fn a_backup_is_a_whole_folder_of_its_own_in_the_place_named() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let place = scratch.path().join("elsewhere");
        std::fs::create_dir(&place).unwrap();
        std::fs::write(dir.config_toml(), "log_level = \"warn\"\n").unwrap();
        let backups = Backups::new(Some(place.clone()));

        let first = backups
            .take(&dir, AT, BackupReason::OnDemand, About::default())
            .unwrap();
        assert_eq!(first.path, place.join("ritornel-backup-2025-11-21-170102"));
        let mut names: Vec<_> = std::fs::read_dir(&first.path)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        // No library was made, so there is none to copy.
        assert_eq!(
            names,
            ["README.txt", "backup.json", "config.toml", "server.db"]
        );
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(first.path.join("backup.json")).unwrap())
                .unwrap();
        assert_eq!(manifest["serverVersion"], env!("RITORNEL_VERSION_DISPLAY"));
        assert_eq!(manifest["reason"], "on_demand");
        // The two databases are copied one after the other, and the README
        // says what that means for a listen heard meanwhile.
        let readme = std::fs::read_to_string(first.path.join("README.txt")).unwrap();
        assert!(readme.contains("server.db first, then"), "{readme}");
        // It names the data directory it was taken from, whatever the
        // system.
        assert!(
            readme.contains(&format!("\n  {}\n", dir.root().display())),
            "{readme}"
        );
        assert!(!readme.contains("Application Support"), "{readme}");
        assert_eq!(manifest["takenAt"], "2025-11-21T17:01:02.123Z");

        // A second in the same second is told apart, and nothing is left
        // half written.
        let second = backups
            .take(&dir, AT, BackupReason::OnDemand, About::default())
            .unwrap();
        assert_eq!(
            second.path,
            place.join("ritornel-backup-2025-11-21-170102-2")
        );
        assert!(std::fs::read_dir(&place).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with('.')
        }));
        // And nothing was written in the data directory.
        assert!(!dir.backups().exists());
    }

    #[test]
    fn a_backup_of_a_library_with_nothing_waiting_to_be_sent_holds_nothing_back() {
        use ritornel_engine::{LibraryStore, WriteRequest};
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let store = ServerStore::open(&dir.server_db(), Arc::new(SystemClock), Arc::new(OsEntropy))
            .unwrap();
        let (identity, _) = store.ensure_identity("desk").unwrap();
        let open = |path: &Path| {
            LibraryStore::open(
                path,
                identity.server_id,
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
            )
            .unwrap()
        };
        let (library, _) = LibraryStore::create(
            &dir.library_db(),
            &identity,
            WriteRequest {
                method: "library.create",
                command: None,
                client: None,
            },
            |_| String::new(),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .unwrap();
        store.claim_library(library.library_id()).unwrap();
        drop(library);
        let place = elsewhere(&scratch);
        let taken = backup(&dir, &place, About::default()).unwrap();
        // With no service accounts there is nothing to hold back.
        assert_eq!(
            open(&dir.library_db())
                .history()
                .any_held_for_import()
                .unwrap(),
            None
        );
        assert_eq!(
            open(&taken.path.join("library.db"))
                .history()
                .any_held_for_import()
                .unwrap(),
            None
        );
        let readme = std::fs::read_to_string(taken.path.join("README.txt")).unwrap();
        // Nor does its README say scrobbling waits.
        assert!(!readme.contains("scrobbles nothing"), "{readme}");
    }

    #[test]
    fn a_backup_of_a_library_with_accounts_holds_each_even_without_pending_deliveries() {
        use ritornel_engine::{LibraryStore, WriteRequest};
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let store = ServerStore::open(&dir.server_db(), Arc::new(SystemClock), Arc::new(OsEntropy))
            .unwrap();
        let (identity, _) = store.ensure_identity("desk").unwrap();
        let open = |path: &Path| {
            LibraryStore::open(
                path,
                identity.server_id,
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
            )
            .unwrap()
        };
        let (library, _) = LibraryStore::create(
            &dir.library_db(),
            &identity,
            WriteRequest {
                method: "library.create",
                command: None,
                client: None,
            },
            |_| String::new(),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .unwrap();
        store.claim_library(library.library_id()).unwrap();
        let first = library
            .history()
            .ensure_service_account("lastfm", "first", None)
            .unwrap();
        let second = library
            .history()
            .ensure_service_account("lastfm", "second", None)
            .unwrap();
        drop(library);
        let place = elsewhere(&scratch);
        let taken = backup(&dir, &place, About::default()).unwrap();
        // The live library is untouched; the backup holds every account.
        assert_eq!(
            open(&dir.library_db())
                .history()
                .any_held_for_import()
                .unwrap(),
            None
        );
        let copy = open(&taken.path.join("library.db"));
        assert!(copy.history().held_for_import(first).unwrap().is_some());
        assert!(copy.history().held_for_import(second).unwrap().is_some());
        let readme = std::fs::read_to_string(taken.path.join("README.txt")).unwrap();
        assert!(readme.contains("scrobbles nothing"), "{readme}");
    }

    #[test]
    fn two_writers_backing_up_to_one_place_in_the_same_second_write_two_backups() {
        let scratch = Scratch::new();
        let place = scratch.path().join("shared");
        std::fs::create_dir(&place).unwrap();
        // Two writers backing up one data directory into a place that is
        // no one's yet: both claim it, and both have it.
        let dir = data(&scratch);
        let taken: Vec<_> = (0..2)
            .map(|n| {
                let dir = dir.clone();
                let place = place.clone();
                std::thread::spawn(move || {
                    let backups = Backups::new(Some(place));
                    let taken: Vec<_> = (0..10)
                        .map(|_| {
                            backups
                                .take(&dir, AT, BackupReason::OnDemand, About::default())
                                .unwrap()
                                .path
                        })
                        .collect();
                    (n, taken)
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .flat_map(|thread| thread.join().unwrap().1)
            .collect();
        let mut names: Vec<_> = taken.iter().collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), 20);
        for backup in &taken {
            assert!(backup.join("server.db").is_file(), "{backup:?}");
        }
    }

    // A link is made differently on each system, and on Windows only with
    // a privilege a test does not have.
    #[cfg(unix)]
    #[test]
    fn a_place_that_has_come_to_lead_into_the_data_directory_is_refused() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let place = scratch.path().join("alias");
        std::os::unix::fs::symlink(dir.root(), &place).unwrap();
        let backups = Backups::new(Some(place.join("later")));
        std::fs::create_dir(dir.root().join("later")).unwrap();
        let refused = backups
            .take(&dir, AT, BackupReason::OnDemand, About::default())
            .unwrap_err();
        assert!(matches!(refused, BackupError::Inside(_)), "{refused}");
        assert_eq!(
            std::fs::read_dir(dir.root().join("later")).unwrap().count(),
            0
        );
    }

    #[test]
    fn prune_keeps_what_the_backup_it_follows_holds() {
        use ritornel_engine::{LibraryStore, WriteRequest};
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let server =
            ServerStore::open(&dir.server_db(), Arc::new(SystemClock), Arc::new(OsEntropy))
                .unwrap();
        let (identity, _) = server.ensure_identity("desk").unwrap();
        let place = elsewhere(&scratch);
        let backups = Backups::new(Some(place.clone()));
        let before = About {
            server_id: Some(identity.server_id),
            ..About::default()
        };
        // More backups from before there was a library than are kept.
        let first = backups
            .take(&dir, AT, BackupReason::OnDemand, before)
            .unwrap();
        for n in 2..=32 {
            let copy = place.join(format!("ritornel-backup-{}-{n}", stamp(AT)));
            std::fs::create_dir(&copy).unwrap();
            for file in std::fs::read_dir(&first.path).unwrap() {
                let file = file.unwrap();
                std::fs::copy(file.path(), copy.join(file.file_name())).unwrap();
            }
        }
        let count = || {
            std::fs::read_dir(&place)
                .unwrap()
                .filter(|entry| {
                    let name = entry.as_ref().unwrap().file_name();
                    name.to_string_lossy().starts_with("ritornel-backup-")
                })
                .count()
        };
        assert_eq!(count(), 32);
        // A library is made after the backup asked who the server is, and
        // before it began: the backup holds it, and what it prunes is the
        // library's, not what came before.
        let request = WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        };
        let (library, _) = LibraryStore::create(
            &dir.library_db(),
            &identity,
            request,
            |_| String::new(),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .unwrap();
        server.claim_library(library.library_id()).unwrap();
        backups
            .take(&dir, AT + 1_000, BackupReason::OnDemand, before)
            .unwrap();
        assert_eq!(count(), 33);
    }

    #[test]
    fn inside_holds_another_path_to_the_same_folder() {
        let scratch = Scratch::new();
        let root = scratch.path().join("data");
        std::fs::create_dir_all(root.join("records")).unwrap();
        assert!(is_inside(&root, &root));
        assert!(is_inside(&root.join("records/later"), &root));
        assert!(!is_inside(scratch.path(), &root));
        assert!(!is_inside(&scratch.path().join("beside"), &root));
        assert!(!is_inside(&root.join("../beside"), &root));
        // On macOS the data volume holds every folder again, under a name
        // that resolves to itself: it is the same folder all the same.
        let data_volume = Path::new("/System/Volumes/Data");
        let canonical = root.canonicalize().unwrap();
        if data_volume.is_dir() {
            let relative = canonical.strip_prefix("/").unwrap();
            let again = data_volume.join(relative);
            assert_ne!(again.canonicalize().unwrap(), canonical);
            assert!(is_inside(&again, &root));
            assert!(is_inside(&again.join("records/later"), &root));
            assert!(!is_inside(again.parent().unwrap(), &root));
        }
    }

    #[test]
    fn a_backup_waits_for_a_root_written_to_both_databases_and_holds_both_halves() {
        use ritornel_engine::{LibraryStore, WriteRequest};
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let server =
            ServerStore::open(&dir.server_db(), Arc::new(SystemClock), Arc::new(OsEntropy))
                .unwrap();
        let (identity, _) = server.ensure_identity("desk").unwrap();
        let request = |method| WriteRequest {
            method,
            command: None,
            client: None,
        };
        let (library, _) = LibraryStore::create(
            &dir.library_db(),
            &identity,
            request("library.create"),
            |_| String::new(),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .unwrap();
        server.claim_library(library.library_id()).unwrap();
        let place = elsewhere(&scratch);
        let backups = Backups::new(Some(place));
        let (half, halfway) = std::sync::mpsc::channel();
        let (go, going) = std::sync::mpsc::channel();
        let (done, finished) = std::sync::mpsc::channel();
        let (backups, server, library, dir) = (&backups, &server, &library, &dir);
        let taken = std::thread::scope(|scope| {
            // A root is added as `sources.add` adds one: `server.db`, then
            // `library.db`. A backup is asked for between the two.
            scope.spawn(move || {
                let both = backups.writing_both();
                server.add_root("music", "/invented/music").unwrap();
                half.send(()).unwrap();
                going.recv().unwrap();
                library
                    .add_source(request("sources.add"), "music", |_, _| String::new())
                    .unwrap();
                drop(both);
            });
            halfway.recv().unwrap();
            scope.spawn(move || {
                let taken = backups.take(dir, AT, BackupReason::OnDemand, About::default());
                done.send(taken).unwrap();
            });
            // Given time to, the backup does not finish while the root is
            // half written: it waits for the other half. The wait proves
            // only that, and is far longer than a backup of two empty
            // databases takes.
            let early = finished.recv_timeout(std::time::Duration::from_millis(500));
            go.send(()).unwrap();
            assert!(early.is_err(), "a backup finished with a root half written");
            finished.recv().unwrap().unwrap()
        });
        let copied_server = ServerStore::open(
            &taken.path.join("server.db"),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .unwrap();
        assert_eq!(
            copied_server.roots().unwrap(),
            [("music".to_owned(), "/invented/music".to_owned())]
        );
        let copied_library = rusqlite::Connection::open(taken.path.join("library.db")).unwrap();
        let name: String = copied_library
            .query_row("SELECT name FROM source WHERE role = 'root'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(name, "music");
    }

    #[cfg(feature = "portable-sync")]
    #[test]
    fn backup_waits_for_paired_eject_writes_under_writing_both() {
        use ritornel_engine::{Command, Fingerprint, LibraryStore, WriteRequest};
        use ritornel_store::{InvalidationSet, WriteScope};

        let req = |method: &'static str| WriteRequest {
            method,
            command: None,
            client: None,
        };
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let server =
            ServerStore::open(&dir.server_db(), Arc::new(SystemClock), Arc::new(OsEntropy))
                .unwrap();
        let (identity, _) = server.ensure_identity("desk").unwrap();
        let (library, _) = LibraryStore::create(
            &dir.library_db(),
            &identity,
            req("library.create"),
            |_| String::new(),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .unwrap();
        server.claim_library(library.library_id()).unwrap();
        let target_id = Id::from_bytes([0x99; 16]);
        let scoped = req("test.target").scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
        library
            .write(scoped, move |write| {
                write.connection().execute(
                    "INSERT INTO device
                       (public_uuid, kind, family, removable, name, setup, format_json, id3v1,
                        layout, music_root, when_full, on_connect, read_plays, scrobble_plays,
                        created_at_ms, rev)
                     VALUES (?1, 'portable', 'rockbox', 1, 'Player', 'ready', '{}', 0,
                             'artist_album', 'Music', 'ask', 'nothing', 0, 0, 1, ?2)",
                    rusqlite::params![target_id.as_bytes(), write.rev()],
                )?;
                Ok(String::new())
            })
            .unwrap();
        let eject_cmd = Command {
            id: Id::from_bytes([0x9a; 16]),
            fingerprint: Fingerprint::of("devices.eject", b"eject"),
        };
        server
            .begin_eject(
                eject_cmd,
                "devices.eject",
                Id::from_bytes([0x9b; 16]),
                1,
                vec![target_id],
            )
            .unwrap();

        let place = elsewhere(&scratch);
        let backups = Backups::new(Some(place));
        let (half, halfway) = std::sync::mpsc::channel();
        let (go, going) = std::sync::mpsc::channel();
        let (done, finished) = std::sync::mpsc::channel();
        let (backups, server, library, dir) = (&backups, &server, &library, &dir);
        let taken = std::thread::scope(|scope| {
            scope.spawn(move || {
                let both = backups.writing_both();
                // Simulate the mid-write window between library.db and server.db.
                library.set_sync_ejected_at(&[target_id], AT).unwrap();
                half.send(()).unwrap();
                going.recv().unwrap();
                server
                    .end_eject(
                        library,
                        eject_cmd,
                        Some(ritornel_engine::sync::Eject::Done),
                        Some(AT),
                    )
                    .unwrap();
                drop(both);
            });
            halfway.recv().unwrap();
            scope.spawn(move || {
                let taken = backups.take(dir, AT, BackupReason::OnDemand, About::default());
                done.send(taken).unwrap();
            });
            let early = finished.recv_timeout(std::time::Duration::from_millis(500));
            go.send(()).unwrap();
            assert!(
                early.is_err(),
                "a backup finished with eject state half written"
            );
            finished.recv().unwrap().unwrap()
        });

        let copied_server = ServerStore::open(
            &taken.path.join("server.db"),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .unwrap();
        assert_eq!(
            copied_server.eject(&eject_cmd).unwrap(),
            Some(ritornel_engine::sync::Eject::Done)
        );
        let copied_library = rusqlite::Connection::open(taken.path.join("library.db")).unwrap();
        let stamped: Option<i64> = copied_library
            .query_row(
                "SELECT ejected_at_ms FROM device WHERE public_uuid = ?1",
                [target_id.as_bytes()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stamped, Some(AT));
    }

    fn backup(dir: &DataDir, place: &Path, about: About) -> Result<Taken, BackupError> {
        Backups::new(Some(place.to_owned())).take(dir, AT, BackupReason::OnDemand, about)
    }

    fn elsewhere(scratch: &Scratch) -> PathBuf {
        let place = scratch.path().join("elsewhere");
        std::fs::create_dir_all(&place).unwrap();
        place
    }

    #[test]
    fn a_server_has_no_backup_without_its_own_database() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let place = elsewhere(&scratch);
        std::fs::remove_file(dir.server_db()).unwrap();
        let about = About {
            server_id: Some(Id::from_bytes([0x11; 16])),
            ..About::default()
        };
        assert!(backup(&dir, &place, about).is_err());
        assert_eq!(std::fs::read_dir(&place).unwrap().count(), 0);
    }

    #[test]
    fn a_server_that_holds_a_library_has_no_backup_without_it() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let place = elsewhere(&scratch);
        let about = About {
            library_id: Some(Id::from_bytes([0x1b; 16])),
            ..About::default()
        };
        assert!(backup(&dir, &place, about).is_err());
        assert_eq!(std::fs::read_dir(&place).unwrap().count(), 0);
    }

    // A link to itself is a file whose details cannot be read, as one on a
    // failing disk or in a folder closed to the server is; the link is
    // made differently on each system, and on Windows only with a
    // privilege a test does not have.
    #[cfg(unix)]
    #[test]
    fn a_database_whose_details_cannot_be_read_is_no_database_that_is_not_there() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        with_library(&dir);
        let place = elsewhere(&scratch);
        std::fs::remove_file(dir.library_db()).unwrap();
        std::os::unix::fs::symlink(dir.library_db(), dir.library_db()).unwrap();
        assert!(backup(&dir, &place, About::default()).is_err());
        assert_eq!(std::fs::read_dir(&place).unwrap().count(), 0);
    }

    /// Gives the server in `dir` a library, and answers the server's ID and
    /// the library's.
    fn with_library(dir: &DataDir) -> (Id, Id) {
        use ritornel_engine::{LibraryStore, WriteRequest};
        let store = ServerStore::open(&dir.server_db(), Arc::new(SystemClock), Arc::new(OsEntropy))
            .unwrap();
        let (identity, _) = store.ensure_identity("desk").unwrap();
        let (library, _) = LibraryStore::create(
            &dir.library_db(),
            &identity,
            WriteRequest {
                method: "library.create",
                command: None,
                client: None,
            },
            |_| String::new(),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .unwrap();
        store.claim_library(library.library_id()).unwrap();
        (identity.server_id, library.library_id())
    }

    fn manifest_of(backup: &Path) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(backup.join("backup.json")).unwrap()).unwrap()
    }

    fn readme_of(backup: &Path) -> String {
        std::fs::read_to_string(backup.join("README.txt")).unwrap()
    }

    /// Every finished backup in `place`.
    fn finished(place: &Path) -> Vec<PathBuf> {
        let mut found: Vec<_> = std::fs::read_dir(place)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("ritornel-backup-")
            })
            .collect();
        found.sort();
        found
    }

    /// Copies the folder `from` to `to`, everything in it, as `cp -R` does.
    fn copy_all(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_all(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).unwrap();
            }
        }
    }

    fn server_pending() -> &'static IsPending {
        &|_, database| Ok((database == Database::Server).then_some(Pending { from: 1, to: 2 }))
    }

    #[test]
    fn a_backup_before_a_migration_names_the_server_and_library_it_copied() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let (server, library) = with_library(&dir);
        let place = elsewhere(&scratch);
        let done = before_migrations(&dir, Some(&place), AT, server_pending(), &|_| {}).unwrap();
        let taken = done.taken.unwrap();
        let manifest = manifest_of(&taken.path);
        assert_eq!(manifest["serverId"], serde_json::to_value(server).unwrap());
        assert_eq!(
            manifest["libraryId"],
            serde_json::to_value(library).unwrap()
        );
        assert_eq!(manifest["schemas"]["server"], 1);
        let readme = readme_of(&taken.path);
        assert!(
            readme.contains(&format!("Server ID:  {server}\n")),
            "{readme}"
        );
        assert!(
            readme.contains(&format!("Library ID: {library}\n")),
            "{readme}"
        );
        assert!(
            readme.contains(&format!("\n  {}\n", dir.root().display())),
            "{readme}"
        );
    }

    #[test]
    fn a_backup_before_a_migration_of_a_server_without_a_library_names_only_the_server() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let place = elsewhere(&scratch);
        let done = before_migrations(&dir, Some(&place), AT, server_pending(), &|_| {}).unwrap();
        let taken = done.taken.unwrap();
        let manifest = manifest_of(&taken.path);
        assert!(manifest["serverId"].is_string(), "{manifest}");
        assert!(manifest["libraryId"].is_null(), "{manifest}");
        let readme = readme_of(&taken.path);
        assert!(readme.contains("Server ID:  "), "{readme}");
        assert!(!readme.contains("Library ID"), "{readme}");

        // With neither database there to read, it names neither, and the
        // migration is not stopped.
        let bare = Scratch::new();
        let dir = DataDir::prepare(bare.path().join("data")).unwrap();
        std::fs::remove_file(dir.server_db()).unwrap();
        std::fs::write(dir.library_db(), b"").unwrap();
        let done = before_migrations(&dir, Some(&place), AT, server_pending(), &|_| {}).unwrap();
        // That one is another data directory's, so it is kept beside the
        // data.
        assert!(done.taken.is_none());
        let kept = finished(&dir.backups());
        assert_eq!(kept.len(), 1);
        let manifest = manifest_of(&kept[0]);
        assert!(manifest["serverId"].is_null(), "{manifest}");
        assert!(manifest["libraryId"].is_null(), "{manifest}");
        assert!(!readme_of(&kept[0]).contains(" ID: "));
    }

    #[test]
    fn a_copy_of_a_data_directory_writes_no_backup_into_the_backup_folder_of_what_it_copied() {
        let scratch = Scratch::new();
        let original = data(&scratch);
        let (server, library) = with_library(&original);
        let place = elsewhere(&scratch);
        std::fs::write(
            original.config_toml(),
            format!("backup_dir = {:?}\n", place.to_str().unwrap()),
        )
        .unwrap();
        let first = backup(&original, &place, About::default()).unwrap();
        let marker = std::fs::read_to_string(place.join(OWNER_FILE)).unwrap();
        assert_eq!(
            marker.lines().next().unwrap(),
            plain_path(&resolved(original.root())).to_string_lossy()
        );
        crate::platform::assert_private_mode(&place.join(OWNER_FILE));

        // `cp -R`: the same settings, and so the same backup folder, and
        // the same server and library.
        let trial = scratch.path().join("trial");
        copy_all(original.root(), &trial);
        let copy = DataDir::prepare(trial).unwrap();
        assert_eq!(recorded(&copy.server_db(), Database::Server), Some(server));
        assert_eq!(
            recorded(&copy.library_db(), Database::Library),
            Some(library)
        );

        // Before a migration, its copy is kept in its own data directory,
        // and the backup folder is not written.
        let done = before_migrations(&copy, Some(&place), AT, server_pending(), &|_| {}).unwrap();
        assert!(done.taken.is_none());
        let failed = done.failed.unwrap();
        assert!(
            failed.contains("holds the backups of the data directory"),
            "{failed}"
        );
        assert!(failed.contains("--backup-dir"), "{failed}");
        assert!(failed.contains(OWNER_FILE), "{failed}");
        assert_eq!(finished(&place), std::slice::from_ref(&first.path));
        let kept = finished(&copy.backups());
        assert_eq!(kept.len(), 1);
        assert_eq!(
            manifest_of(&kept[0])["libraryId"],
            serde_json::to_value(library).unwrap()
        );

        // Asked for, a backup is refused, and it says what to do.
        let refused = backup(&copy, &place, About::default()).unwrap_err();
        let BackupError::Foreign { owner, ours, .. } = &refused else {
            panic!("{refused}");
        };
        assert!(same_dir(owner, &resolved(original.root())), "{refused}");
        assert_eq!(ours, &resolved(copy.root()));
        assert_eq!(finished(&place), std::slice::from_ref(&first.path));

        // The original goes on backing up there.
        let second = backup(&original, &place, About::default()).unwrap();
        assert_eq!(finished(&place), [first.path, second.path]);
    }

    #[test]
    fn a_backup_folder_older_versions_wrote_to_belongs_to_its_earliest_backup() {
        let scratch = Scratch::new();
        let original = data(&scratch);
        let place = elsewhere(&scratch);
        let other = Scratch::new();
        let copy = data(&other);
        // As older versions left it: no file naming its data directory, a
        // backup of the original, and a later one a copy wrote there.
        // The copy's sorts first by name, as an on-demand backup sorts
        // before one taken before a migration in the same second, but it
        // was taken later.
        legacy(
            &place,
            "ritornel-backup-2025-01-01-000000",
            json!({ "takenAtMs": 2_000, "from": copy.root() }),
        );
        legacy(
            &place,
            "ritornel-backup-2025-01-01-000000-before-migration",
            json!({ "takenAtMs": 1_000, "from": original.root() }),
        );
        let refused = backup(&copy, &place, About::default()).unwrap_err();
        assert!(matches!(refused, BackupError::Foreign { .. }), "{refused}");
        assert!(!place.join(OWNER_FILE).exists());

        let taken = backup(&original, &place, About::default()).unwrap();
        assert!(taken.path.join("server.db").is_file());
        // From then on the file names it.
        let marker = std::fs::read_to_string(place.join(OWNER_FILE)).unwrap();
        assert!(same_dir(
            Path::new(marker.lines().next().unwrap()),
            &resolved(original.root())
        ));
        assert!(matches!(
            backup(&copy, &place, About::default()),
            Err(BackupError::Foreign { .. })
        ));
    }

    /// A backup as an older version left it, with only `manifest` in it.
    fn legacy(place: &Path, name: &str, manifest: serde_json::Value) {
        std::fs::create_dir(place.join(name)).unwrap();
        std::fs::write(
            place.join(name).join("backup.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn two_data_directories_racing_for_an_empty_backup_folder_leave_it_one_owner() {
        for _ in 0..20 {
            let scratch = Scratch::new();
            let place = elsewhere(&scratch);
            let dirs = [
                DataDir::prepare(scratch.path().join("one")).unwrap(),
                DataDir::prepare(scratch.path().join("two")).unwrap(),
            ];
            for dir in &dirs {
                ServerStore::open(&dir.server_db(), Arc::new(SystemClock), Arc::new(OsEntropy))
                    .unwrap()
                    .ensure_identity("desk")
                    .unwrap();
            }
            let start = Arc::new(std::sync::Barrier::new(2));
            let done: Vec<_> = dirs
                .iter()
                .cloned()
                .map(|dir| {
                    let (place, start) = (place.clone(), start.clone());
                    std::thread::spawn(move || {
                        start.wait();
                        let done = backup(&dir, &place, About::default());
                        (dir.root().to_owned(), done)
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect();
            let won: Vec<_> = done.iter().filter(|(_, done)| done.is_ok()).collect();
            assert_eq!(won.len(), 1, "{done:?}");
            let (winner, _) = won[0];
            for (_, lost) in done.iter().filter(|(_, done)| done.is_err()) {
                assert!(matches!(lost, Err(BackupError::Foreign { .. })), "{lost:?}");
            }
            // Only the winner's backup is there, and the folder is its.
            let backups = finished(&place);
            assert_eq!(backups.len(), 1);
            assert_eq!(manifest_of(&backups[0])["from"], winner.to_str().unwrap());
            assert!(matches!(
                owner(&place).unwrap(),
                Owner::Named(owner) if same_dir(&owner, &resolved(winner))
            ));
        }
    }

    #[test]
    fn a_first_backup_that_fails_leaves_the_folder_no_ones() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let place = elsewhere(&scratch);
        std::fs::remove_file(dir.server_db()).unwrap();
        let about = About {
            server_id: Some(Id::from_bytes([0x11; 16])),
            ..About::default()
        };
        assert!(backup(&dir, &place, about).is_err());
        assert_eq!(std::fs::read_dir(&place).unwrap().count(), 0);
        // So another data directory may still have it.
        let other = Scratch::new();
        backup(&data(&other), &place, About::default()).unwrap();
    }

    #[test]
    fn a_backup_folder_older_versions_wrote_to_is_written_to_by_none_while_its_owner_is_in_doubt() {
        let scratch = Scratch::new();
        let original = data(&scratch);
        let other = Scratch::new();
        let copy = data(&other);
        let earliest = "ritornel-backup-2025-01-01-000000";
        type Make<'a> = Box<dyn Fn(&Path) + 'a>;
        let cases: Vec<(&str, Make<'_>)> = vec![
            (
                "cannot read backup.json",
                Box::new(|place| std::fs::create_dir(place.join(earliest)).unwrap()),
            ),
            (
                "is not JSON",
                Box::new(|place| {
                    std::fs::create_dir(place.join(earliest)).unwrap();
                    std::fs::write(place.join(earliest).join("backup.json"), b"{ not").unwrap();
                }),
            ),
            (
                "does not say when",
                Box::new(|place| legacy(place, earliest, json!({ "from": original.root() }))),
            ),
            (
                "does not name the data directory",
                Box::new(|place| {
                    legacy(place, earliest, json!({ "takenAtMs": 1_000, "from": "" }));
                }),
            ),
            (
                "does not name the data directory",
                Box::new(|place| {
                    legacy(
                        place,
                        earliest,
                        json!({ "takenAtMs": 1_000, "from": "relative/data" }),
                    );
                }),
            ),
            (
                "same moment from different data directories",
                Box::new(|place| {
                    legacy(
                        place,
                        earliest,
                        json!({ "takenAtMs": 1_000, "from": original.root() }),
                    );
                    legacy(
                        place,
                        "ritornel-backup-2025-01-01-000000-2",
                        json!({ "takenAtMs": 1_000, "from": copy.root() }),
                    );
                }),
            ),
        ];
        for (why, make) in cases {
            let folder = Scratch::new();
            let place = elsewhere(&folder);
            // A backup of the original, after the one in doubt.
            legacy(
                &place,
                "ritornel-backup-2025-06-01-000000",
                json!({ "takenAtMs": 9_000, "from": original.root() }),
            );
            make(&place);
            let before = std::fs::read_dir(&place).unwrap().count();
            for dir in [&original, &copy] {
                let refused = backup(dir, &place, About::default()).unwrap_err();
                assert!(
                    matches!(refused, BackupError::Unclear { .. }),
                    "{why}: {refused}"
                );
                assert!(refused.to_string().contains(why), "{refused}");
                assert!(refused.to_string().contains(OWNER_FILE), "{refused}");
            }
            assert_eq!(std::fs::read_dir(&place).unwrap().count(), before, "{why}");
        }
    }

    #[test]
    fn a_file_that_names_no_absolute_data_directory_is_written_past_by_none() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let cases: [(&[u8], &str); 4] = [
            (b"\nsomething\n", "names no data directory"),
            (b"   \r\n", "names no data directory"),
            (b"relative/data\n", "not an absolute path"),
            (b"/data/\xff\xfe\n", "not UTF-8"),
        ];
        for (text, why) in cases {
            let folder = Scratch::new();
            let place = elsewhere(&folder);
            std::fs::write(place.join(OWNER_FILE), text).unwrap();
            let refused = backup(&dir, &place, About::default()).unwrap_err();
            assert!(matches!(refused, BackupError::Unclear { .. }), "{refused}");
            assert!(refused.to_string().contains(why), "{refused}");
            assert!(finished(&place).is_empty());
            assert_eq!(std::fs::read(place.join(OWNER_FILE)).unwrap(), text);
        }

        // Nor one that is a folder.
        let folder = Scratch::new();
        let place = elsewhere(&folder);
        std::fs::create_dir(place.join(OWNER_FILE)).unwrap();
        let refused = backup(&dir, &place, About::default()).unwrap_err();
        assert!(
            refused.to_string().contains("not a plain file"),
            "{refused}"
        );
    }

    // A link is made differently on each system, and on Windows only with
    // a privilege a test does not have.
    #[cfg(unix)]
    #[test]
    fn a_file_naming_the_owner_that_is_a_link_is_written_past_by_none() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let place = elsewhere(&scratch);
        // Even one that leads nowhere, which reading would take for no
        // file at all.
        std::os::unix::fs::symlink(scratch.path().join("nowhere"), place.join(OWNER_FILE)).unwrap();
        let refused = backup(&dir, &place, About::default()).unwrap_err();
        assert!(
            refused.to_string().contains("not a plain file"),
            "{refused}"
        );
        assert!(finished(&place).is_empty());
        assert!(!scratch.path().join("nowhere").exists());

        // Nor, with no such file, one whose backup is a link that leads
        // nowhere.
        let older = Scratch::new();
        let place = elsewhere(&older);
        std::os::unix::fs::symlink(
            older.path().join("nowhere"),
            place.join("ritornel-backup-2025-01-01-000000"),
        )
        .unwrap();
        let refused = backup(&dir, &place, About::default()).unwrap_err();
        assert!(matches!(refused, BackupError::Unclear { .. }), "{refused}");
        assert!(!place.join(OWNER_FILE).exists());
    }

    // A link is made differently on each system, and on Windows only with
    // a privilege a test does not have.
    #[cfg(unix)]
    #[test]
    fn a_way_back_that_leads_out_of_the_data_directory_is_not_written_through() {
        let scratch = Scratch::new();
        let original = data(&scratch);
        let place = elsewhere(&scratch);
        backup(&original, &place, About::default()).unwrap();
        let other = Scratch::new();
        let copy = data(&other);
        // The copy's `backups/` leads to the folder it is refused.
        std::os::unix::fs::symlink(&place, copy.backups()).unwrap();
        let Err(error) = before_migrations(&copy, Some(&place), AT, server_pending(), &|_| {})
        else {
            panic!("migrated through a link out of the data directory");
        };
        assert!(
            error
                .to_string()
                .contains("leads out of the data directory"),
            "{error}"
        );
        assert_eq!(finished(&place).len(), 1);
        assert!(before_migrations(&copy, None, AT, server_pending(), &|_| {}).is_err());
        assert_eq!(finished(&place).len(), 1);

        // Nor one that leads nowhere, which would be made where it leads.
        let nowhere = other.path().join("nowhere");
        std::fs::remove_file(copy.backups()).unwrap();
        std::os::unix::fs::symlink(&nowhere, copy.backups()).unwrap();
        assert!(before_migrations(&copy, None, AT, server_pending(), &|_| {}).is_err());
        assert!(!nowhere.exists());
    }

    #[test]
    fn a_data_directory_restored_where_it_was_backs_up_where_it_did() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        with_library(&dir);
        let place = elsewhere(&scratch);
        let taken = backup(&dir, &place, About::default()).unwrap();

        // Lost, and put back from the backup into an empty data directory
        // at the same path.
        std::fs::remove_dir_all(dir.root()).unwrap();
        std::fs::create_dir(dir.root()).unwrap();
        for name in ["server.db", "library.db"] {
            std::fs::copy(taken.path.join(name), dir.root().join(name)).unwrap();
        }
        let restored = DataDir::prepare(dir.root().to_owned()).unwrap();
        let again = backup(&restored, &place, About::default()).unwrap();
        assert_eq!(finished(&place), [taken.path.clone(), again.path]);

        // Put back somewhere else, it is a data directory of its own
        // until the file says it replaces the one before.
        let moved = scratch.path().join("moved");
        std::fs::create_dir(&moved).unwrap();
        for name in ["server.db", "library.db"] {
            std::fs::copy(taken.path.join(name), moved.join(name)).unwrap();
        }
        let moved = DataDir::prepare(moved).unwrap();
        let refused = backup(&moved, &place, About::default()).unwrap_err();
        assert!(matches!(refused, BackupError::Foreign { .. }), "{refused}");
        let readme = readme_of(&taken.path);
        assert!(readme.contains(OWNER_FILE), "{readme}");
        // As an editor may save it.
        std::fs::write(
            place.join(OWNER_FILE),
            format!("\u{feff}{}\r\n", moved.root().display()),
        )
        .unwrap();
        backup(&moved, &place, About::default()).unwrap();
        assert!(matches!(
            backup(&restored, &place, About::default()),
            Err(BackupError::Foreign { .. })
        ));
    }

    // A link is made differently on each system, and on Windows only with
    // a privilege a test does not have.
    #[cfg(unix)]
    #[test]
    fn a_data_directory_and_a_backup_folder_are_the_same_by_any_link_to_them() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let place = elsewhere(&scratch);
        let by_link = scratch.path().join("data-link");
        std::os::unix::fs::symlink(dir.root(), &by_link).unwrap();
        let place_by_link = scratch.path().join("elsewhere-link");
        std::os::unix::fs::symlink(&place, &place_by_link).unwrap();

        // Marked by a server on the link.
        let linked = DataDir::prepare(by_link.clone()).unwrap();
        backup(&linked, &place_by_link, About::default()).unwrap();
        // Known by the server on the folder itself, by either path.
        backup(&dir, &place, About::default()).unwrap();
        backup(&dir, &place_by_link, About::default()).unwrap();
        // And with a trailing separator.
        let trailing = PathBuf::from(format!("{}/", dir.root().display()));
        backup(
            &DataDir::prepare(trailing).unwrap(),
            &place,
            About::default(),
        )
        .unwrap();
        assert_eq!(finished(&place).len(), 4);

        // A backup older versions wrote from the link is the folder's too.
        let older = Scratch::new();
        let place = elsewhere(&older);
        legacy(
            &place,
            "ritornel-backup-2025-01-01-000000",
            json!({ "takenAtMs": 1_000, "from": by_link }),
        );
        backup(&dir, &place, About::default()).unwrap();
    }

    #[test]
    fn a_settings_file_only_its_owner_may_change_is_copied_all_the_same() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let place = elsewhere(&scratch);
        std::fs::write(dir.config_toml(), "log_level = \"warn\"\n").unwrap();
        let mut read_only = std::fs::metadata(dir.config_toml()).unwrap().permissions();
        read_only.set_readonly(true);
        std::fs::set_permissions(dir.config_toml(), read_only).unwrap();
        let taken = backup(&dir, &place, About::default()).unwrap();
        assert_eq!(
            std::fs::read_to_string(taken.path.join("config.toml")).unwrap(),
            "log_level = \"warn\"\n"
        );
    }

    #[test]
    fn every_file_of_a_backup_is_its_owners_alone() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let place = elsewhere(&scratch);
        std::fs::write(dir.config_toml(), "log_level = \"warn\"\n").unwrap();
        let taken = backup(&dir, &place, About::default()).unwrap();
        crate::platform::assert_private_mode(&taken.path);
        for name in ["server.db", "config.toml", "backup.json", "README.txt"] {
            crate::platform::assert_private_mode(&taken.path.join(name));
        }
    }

    #[test]
    fn with_neither_place_to_copy_to_no_migration_is_run() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        // The named folder is not there, and where the way back would go
        // is a file.
        std::fs::write(dir.backups(), b"").unwrap();
        let pending: &IsPending =
            &|_, database| Ok((database == Database::Server).then_some(Pending { from: 1, to: 2 }));
        assert!(
            before_migrations(
                &dir,
                Some(&scratch.path().join("unplugged")),
                AT,
                pending,
                &|_| {}
            )
            .is_err()
        );
    }

    #[test]
    fn a_place_that_is_not_there_is_never_made() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let place = scratch.path().join("Volumes/Unplugged/Backups");
        let backups = Backups::new(Some(place.clone()));
        let refused = backups
            .take(&dir, AT, BackupReason::OnDemand, About::default())
            .unwrap_err();
        assert!(matches!(&refused, BackupError::Missing(path) if *path == place));
        assert!(!scratch.path().join("Volumes").exists());
    }

    #[test]
    fn the_copy_and_then_the_migration_are_said_as_they_come() {
        let pending: &IsPending =
            &|_, database| Ok((database == Database::Server).then_some(Pending { from: 1, to: 2 }));
        let none: &IsPending = &|_, _| Ok(None);
        let said = |place: Option<&Path>, pending: &IsPending| {
            let scratch = Scratch::new();
            let dir = data(&scratch);
            let steps = std::cell::RefCell::new(Vec::new());
            let done = before_migrations(&dir, place, AT, pending, &|step| {
                steps.borrow_mut().push(step);
            });
            (done.is_ok(), steps.into_inner())
        };
        let scratch = Scratch::new();
        let place = scratch.path().join("elsewhere");
        std::fs::create_dir(&place).unwrap();
        assert_eq!(said(Some(&place), none), (true, vec![]));
        let both = vec![Preparing::Backup, Preparing::Migration];
        assert_eq!(said(Some(&place), pending), (true, both.clone()));
        assert_eq!(said(None, pending), (true, both));
    }

    #[test]
    fn a_migration_is_copied_for_first_to_the_place_or_else_into_the_data_directory() {
        let pending: &dyn Fn(&Path, Database) -> _ =
            &|_, database| Ok((database == Database::Server).then_some(Pending { from: 1, to: 2 }));
        let none: &IsPending = &|_, _| Ok(None);

        // Nothing to migrate: nothing is copied.
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let place = scratch.path().join("elsewhere");
        std::fs::create_dir(&place).unwrap();
        let done = before_migrations(&dir, Some(&place), AT, none, &|_| {}).unwrap();
        assert!(done.taken.is_none() && done.failed.is_none());
        assert_eq!(std::fs::read_dir(&place).unwrap().count(), 0);

        // A place named: the backup goes there, and nothing beside the data.
        let done = before_migrations(&dir, Some(&place), AT, pending, &|_| {}).unwrap();
        assert_eq!(
            done.taken.unwrap().path,
            place.join("ritornel-backup-2025-11-21-170102-before-migration")
        );
        assert!(!dir.backups().exists());

        migrations_finished(&dir);
        // None named: the way back is kept in the data directory, and it
        // is not a backup.
        let done = before_migrations(&dir, None, AT, pending, &|_| {}).unwrap();
        assert!(done.taken.is_none() && done.failed.is_none());
        assert!(
            dir.backups()
                .join("ritornel-backup-2025-11-21-170102-before-migration/server.db")
                .is_file()
        );

        migrations_finished(&dir);
        // A place that cannot be written: the way back is kept all the
        // same, and the failure is said.
        let unplugged = scratch.path().join("unplugged");
        let done = before_migrations(&dir, Some(&unplugged), AT, pending, &|_| {}).unwrap();
        assert!(done.taken.is_none());
        assert!(done.failed.unwrap().contains("is not there"));
        assert!(
            dir.backups()
                .join("ritornel-backup-2025-11-21-170102-before-migration-2/server.db")
                .is_file()
        );
    }

    #[test]
    fn fresh_hub_at_same_path_prunes_only_its_own_backups() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let archived_ids = with_library(&dir);
        let place = elsewhere(&scratch);
        let archived = backup(&dir, &place, About::default()).unwrap().path;

        std::fs::remove_dir_all(dir.root()).unwrap();
        let fresh = data(&scratch);
        assert_eq!(fresh.root(), dir.root());
        let (server_id, library_id) = with_library(&fresh);
        assert_ne!(server_id, archived_ids.0);
        assert_ne!(library_id, archived_ids.1);

        let about = About {
            server_id: Some(server_id),
            library_id: Some(library_id),
            ..About::default()
        };
        let backups = Backups::new(Some(place.clone()));
        let mut expected = vec![archived];
        for i in 1..=DEFAULT_KEEP + 1 {
            let at = AT + i as i64 * 1_000;
            let taken = backups
                .take(&fresh, at, BackupReason::OnDemand, about)
                .unwrap();
            if i > 1 {
                expected.push(taken.path);
            }
        }
        assert_eq!(finished(&place), expected);
    }

    #[test]
    fn pruning_requires_both_manifest_ids_to_match() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let (server_id, library_id) = with_library(&dir);
        let about = About {
            server_id: Some(server_id),
            library_id: Some(library_id),
            ..About::default()
        };
        let place = elsewhere(&scratch);
        let original = backup(&dir, &place, about).unwrap();
        let other_id = json!(Id::from_bytes([0x99; 16]));
        let mut preserved = Vec::new();
        for field in ["serverId", "libraryId"] {
            for value in [
                None,
                Some(json!(null)),
                Some(json!("")),
                Some(json!("not-a-uuid")),
                Some(other_id.clone()),
            ] {
                let name = format!("ritornel-backup-{}-{}", stamp(AT), preserved.len() + 2);
                let folder = place.join(name);
                copy_all(&original.path, &folder);
                let mut manifest = manifest_of(&folder);
                if let Some(value) = value {
                    manifest[field] = value;
                } else {
                    manifest.as_object_mut().unwrap().remove(field);
                }
                let bytes = serde_json::to_vec(&manifest).unwrap();
                std::fs::write(folder.join("backup.json"), &bytes).unwrap();
                preserved.push((folder, bytes));
            }
        }
        assert_eq!(prune(&place, dir.root(), about, 0, None).unwrap(), 1);
        assert!(!original.path.exists());
        for (folder, bytes) in preserved {
            assert_eq!(std::fs::read(folder.join("backup.json")).unwrap(), bytes);
            assert!(folder.join("library.db").is_file());
        }
    }

    #[test]
    fn server_without_library_keeps_its_newest_matching_backups() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let place = elsewhere(&scratch);
        let about = About {
            server_id: recorded(&dir.server_db(), Database::Server),
            ..About::default()
        };
        let oldest = backup(&dir, &place, about).unwrap().path;
        let manifest = manifest_of(&oldest);
        assert_eq!(manifest.get("libraryId"), Some(&json!(null)));

        let other_id = json!(Id::from_bytes([0x99; 16]));
        let mut expected = Vec::new();
        for (field, value) in [
            ("serverId", Some(other_id.clone())),
            ("libraryId", Some(other_id)),
            ("libraryId", None),
        ] {
            let mut other = manifest.clone();
            if let Some(value) = value {
                other[field] = value;
            } else {
                other.as_object_mut().unwrap().remove(field);
                let parsed: Manifest = serde_json::from_value(other.clone()).unwrap();
                assert_eq!(
                    parsed.identity, None,
                    "missing libraryId must be ineligible"
                );
            }
            let name = format!("ritornel-backup-{}-{}", stamp(AT), expected.len() + 2);
            let folder = place.join(name);
            copy_all(&oldest, &folder);
            std::fs::write(
                folder.join("backup.json"),
                serde_json::to_vec(&other).unwrap(),
            )
            .unwrap();
            expected.push(folder);
        }

        let backups = Backups::new(Some(place.clone()));
        for i in 1..=DEFAULT_KEEP {
            let at = AT + i as i64 * 1_000;
            let taken = backups
                .take(&dir, at, BackupReason::OnDemand, about)
                .unwrap();
            expected.push(taken.path);
        }
        assert!(!oldest.exists());
        assert_eq!(finished(&place), expected);
    }

    #[test]
    fn owned_folder_pruning_preserves_siblings_foreign_backups() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let other = DataDir::prepare(scratch.path().join("other-data")).unwrap();
        let place = elsewhere(&scratch);
        let backups = Backups::new(Some(place.clone()));

        let (server_id, library_id) = with_library(&dir);
        let about = About {
            server_id: Some(server_id),
            library_id: Some(library_id),
            ..About::default()
        };

        let mut taken = Vec::new();
        for i in 0..4_i64 {
            taken.push(
                backups
                    .take(
                        &dir,
                        AT + i * 2_000,
                        BackupReason::OnDemand,
                        About::default(),
                    )
                    .unwrap()
                    .path,
            );
        }
        // Add sibling non-backup file, non-backup directory, partial folder,
        // before-migration copy, unowned backup-named folder, and foreign backup.
        let sibling_file = place.join("operator-notes.txt");
        std::fs::write(&sibling_file, b"keep me").unwrap();
        let unrelated_dir = place.join("manual-archive");
        std::fs::create_dir(&unrelated_dir).unwrap();
        std::fs::write(unrelated_dir.join("notes.txt"), b"keep dir").unwrap();
        let partial_dir = place.join(".ritornel-backup-2025-11-21-170102.partial");
        std::fs::create_dir(&partial_dir).unwrap();
        let pre_mig = before_migrations(&dir, Some(&place), AT + 1_000, server_pending(), &|_| {})
            .unwrap()
            .taken
            .unwrap()
            .path;
        let unowned_dir = place.join("ritornel-backup-2024-02-02-000000");
        std::fs::create_dir(&unowned_dir).unwrap();
        std::fs::write(unowned_dir.join("user-note.txt"), b"not ours").unwrap();
        let foreign_backup = place.join(format!("ritornel-backup-{}", stamp(3_000)));
        std::fs::create_dir(&foreign_backup).unwrap();
        std::fs::write(foreign_backup.join("server.db"), b"").unwrap();
        std::fs::write(foreign_backup.join("README.txt"), b"foreign").unwrap();
        std::fs::write(
            foreign_backup.join("backup.json"),
            serde_json::to_vec(&json!({
                "format": "ritornel-backup",
                "version": MANIFEST_VERSION,
                "reason": "on_demand",
                "takenAtMs": 3_000_i64,
                "includesDerivedTables": true,
                "serverId": about.server_id,
                "libraryId": about.library_id,
                "files": ["server.db"],
                "digests": { "server.db": "0".repeat(64) },
                "from": other.root().to_string_lossy(),
                "canonicalFrom": resolved(other.root()).to_string_lossy(),
            }))
            .unwrap(),
        )
        .unwrap();
        let utf8_file = place.join("ritornel-backup-2025-01-01-00000é");
        std::fs::write(&utf8_file, b"keep").unwrap();

        let removed = prune(&place, dir.root(), about, 2, None).unwrap();
        assert_eq!(removed, 2);
        assert!(utf8_file.is_file());
        assert!(!taken[0].exists());
        assert!(!taken[1].exists());
        assert!(taken[2].is_dir());
        assert!(taken[3].is_dir());
        assert!(sibling_file.is_file());
        assert!(unrelated_dir.join("notes.txt").is_file());
        assert!(partial_dir.is_dir());
        assert!(pre_mig.is_dir());
        assert!(unowned_dir.join("user-note.txt").is_file());
        assert!(foreign_backup.is_dir());
        assert!(place.join(OWNER_FILE).is_file());

        // Pruning with a different data directory is refused and deletes nothing.
        let err = prune(&place, other.root(), about, 0, None).unwrap_err();
        assert!(matches!(err, BackupError::Foreign { .. }));
        assert!(taken[2].is_dir());
        assert!(taken[3].is_dir());

        // A backup directory with a subdirectory named README.txt is never pruned recursively.
        let weird = place.join(format!("ritornel-backup-{}", stamp(1_000)));
        std::fs::create_dir_all(weird.join("README.txt").join("nested")).unwrap();
        std::fs::write(weird.join("server.db"), b"").unwrap();
        std::fs::write(
            weird.join("backup.json"),
            serde_json::to_vec(&json!({
                "format": "ritornel-backup",
                "version": MANIFEST_VERSION,
                "reason": "on_demand",
                "takenAtMs": 1_000_i64,
                "includesDerivedTables": true,
                "serverId": about.server_id,
                "libraryId": about.library_id,
                "files": ["server.db"],
                "digests": { "server.db": "0".repeat(64) },
                "from": dir.root().to_string_lossy(),
                "canonicalFrom": resolved(dir.root()).to_string_lossy(),
            }))
            .unwrap(),
        )
        .unwrap();
        // Incomplete backup (missing declared library.db on disk) never displaces a healthy backup.
        let incomplete = place.join(format!("ritornel-backup-{}", stamp(2_000)));
        std::fs::create_dir(&incomplete).unwrap();
        std::fs::write(incomplete.join("server.db"), b"").unwrap();
        std::fs::write(incomplete.join("README.txt"), b"incomplete").unwrap();
        std::fs::write(
            incomplete.join("backup.json"),
            serde_json::to_vec(&json!({
                "format": "ritornel-backup",
                "version": MANIFEST_VERSION,
                "reason": "on_demand",
                "takenAtMs": 2_000_i64,
                "includesDerivedTables": true,
                "serverId": about.server_id,
                "libraryId": about.library_id,
                "files": ["server.db", "library.db"],
                "digests": { "server.db": "0".repeat(64), "library.db": "0".repeat(64) },
                "from": dir.root().to_string_lossy(),
                "canonicalFrom": resolved(dir.root()).to_string_lossy(),
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(prune(&place, dir.root(), about, 1, None).unwrap(), 1);
        assert!(incomplete.is_dir());
        assert!(weird.join("README.txt").join("nested").is_dir());
        assert!(!taken[2].exists());
        assert!(taken[3].is_dir());

        // Pruning excludes the just-written backup even if the clock stepped backward.
        let backdated = Backups::new(Some(place.clone()))
            .take(&dir, 500, BackupReason::OnDemand, About::default())
            .unwrap()
            .path;
        assert!(backdated.is_dir());
        assert_eq!(
            prune(&place, dir.root(), about, 1, Some(&backdated)).unwrap(),
            1
        );
        assert!(backdated.is_dir());

        // Pruning an unowned folder (Unknown or Inferred without OWNER_FILE) is safe.
        let unknown = scratch.path().join("unknown-place");
        std::fs::create_dir(&unknown).unwrap();
        let unrelated = unknown.join("notes.txt");
        std::fs::write(&unrelated, b"keep").unwrap();
        assert_eq!(prune(&unknown, dir.root(), about, 0, None).unwrap(), 0);
        assert!(unrelated.is_file());
        let legacy = unknown.join("ritornel-backup-2025-01-01-000000");
        std::fs::create_dir(&legacy).unwrap();
        std::fs::write(
            legacy.join("backup.json"),
            serde_json::to_vec(&json!({
                "format": "ritornel-backup",
                "reason": "on_demand",
                "takenAtMs": 1_000_i64,
                "from": dir.root().to_string_lossy(),
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(matches!(
            prune(&unknown, dir.root(), about, 0, None),
            Err(BackupError::Unclear { .. })
        ));
        assert!(legacy.is_dir());
    }

    #[test]
    fn on_demand_backup_manifest_omits_lastfm_secrets() {
        use ritornel_engine::LibraryStore;
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let (server_id, library_id) = with_library(&dir);
        let fake_key = "test_key_never_copied_123";
        let fake_secret = "test_secret_never_copied_456";
        std::fs::write(
            dir.root().join("lastfm.env"),
            format!("SCROBL_API_KEY={fake_key}\nSCROBL_API_SECRET={fake_secret}\n"),
        )
        .unwrap();
        crate::platform::close_to_others(&dir.root().join("lastfm.env")).unwrap();

        {
            let server_conn = rusqlite::Connection::open(dir.server_db()).unwrap();
            server_conn
                .execute(
                    "INSERT INTO transcode_entry
                       (cache_key, present, codec, size_bytes, file_hash, sampled_hash,
                        created_at_ms, last_used_at_ms)
                     VALUES ('0000000000000000000000000000000000000000000000000000000000000001',
                             1, 'opus', 123, zeroblob(32), zeroblob(32), 1, 1)",
                    [],
                )
                .unwrap();
            server_conn
                .execute(
                    "INSERT INTO service_session
                       (service, service_account_uuid, account_name, secret_session_key,
                        subscriber, signed_in_at_ms, scrobble_from_ms, sign_in_again)
                     VALUES ('lastfm', zeroblob(16), 'testuser', 'sk', 0, 100, 200, 0)",
                    [],
                )
                .unwrap();
        }
        {
            let library = LibraryStore::open(
                &dir.library_db(),
                server_id,
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
            )
            .unwrap();
            library
                .history()
                .ensure_service_account("lastfm", "testuser", None)
                .unwrap();
            library.close().unwrap();
        }

        let place = elsewhere(&scratch);
        let about = About {
            server_id: Some(server_id),
            library_id: Some(library_id),
            server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
            library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
        };
        let taken = Backups::new(Some(place))
            .take(&dir, AT, BackupReason::OnDemand, about)
            .unwrap();

        assert!(!taken.path.join("lastfm.env").exists());
        for entry in std::fs::read_dir(&taken.path).unwrap() {
            let bytes = std::fs::read(entry.unwrap().path()).unwrap();
            let text = String::from_utf8_lossy(&bytes);
            assert!(!text.contains(fake_key));
            assert!(!text.contains(fake_secret));
        }

        let manifest = manifest_of(&taken.path);
        assert_eq!(manifest["includesDerivedTables"], true);
        assert_eq!(
            manifest["digests"]["server.db"].as_str().unwrap(),
            sha256_file(&taken.path.join("server.db")).unwrap()
        );
        assert_eq!(
            manifest["digests"]["library.db"].as_str().unwrap(),
            sha256_file(&taken.path.join("library.db")).unwrap()
        );
        assert!(manifest["canonicalFrom"].is_string());
        assert_eq!(manifest["schemas"]["derivedSchema"], 1);
        assert_eq!(
            manifest["schemas"]["normalizer"],
            ritornel_engine::NORMALIZER_VERSION
        );
        assert_eq!(
            manifest["schemas"]["producer"]["catalog"],
            ritornel_engine::CATALOG_VERSION
        );
        assert_eq!(
            manifest["schemas"]["producer"]["resolver"],
            ritornel_engine::RESOLVER_VERSION
        );
        assert_eq!(
            manifest["schemas"]["producer"]["normalizer"],
            ritornel_engine::NORMALIZER_VERSION
        );
        assert_eq!(
            manifest["schemas"]["producer"]["extractor"],
            ritornel_engine::EXTRACTOR_VERSION
        );
        // Manifest round-trips and passes backup directory validation.
        let subdir = open_root_subdir(&taken.path).unwrap();
        let taken_name = taken.path.file_name().unwrap().to_str().unwrap();
        let (parsed, files) =
            validate_backup_dir(&subdir, &resolved(dir.root()), about, taken_name)
                .unwrap()
                .unwrap();
        assert_eq!(parsed.includes_derived_tables, Some(true));
        let reencoded: Manifest =
            serde_json::from_slice(&serde_json::to_vec(&parsed).unwrap()).unwrap();
        assert_eq!(reencoded, parsed);
        assert!(files.contains(&"backup.json".to_owned()));

        let readme = readme_of(&taken.path);
        assert!(readme.contains("RITORNEL_LASTFM_API_KEY"));
        assert!(readme.contains("RITORNEL_LASTFM_API_SECRET"));
        assert!(readme.contains("lastfm.env"));
        assert!(readme.contains("discogs.token"));

        let b_server = rusqlite::Connection::open(taken.path.join("server.db")).unwrap();
        let tx_count: i64 = b_server
            .query_row("SELECT count(*) FROM transcode_entry", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tx_count, 0);
        let scrobble_from: Option<i64> = b_server
            .query_row(
                "SELECT scrobble_from_ms FROM service_session WHERE service = 'lastfm'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(scrobble_from, None);

        let b_lib = rusqlite::Connection::open(taken.path.join("library.db")).unwrap();
        let held: String = b_lib
            .query_row(
                "SELECT value_json FROM library_setting
                 WHERE key GLOB 'scrobbling.held_until_import.*'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(held.contains(&AT.to_string()));
        let derived_exists: bool = b_lib
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE name = 'play_event')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(derived_exists);
    }

    #[test]
    fn backup_rejects_config_toml_aliasing_lastfm_env() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let (server_id, library_id) = with_library(&dir);
        let lfm = dir.root().join("lastfm.env");
        std::fs::write(&lfm, "SCROBL_API_KEY=k\nSCROBL_API_SECRET=s\n").unwrap();
        std::fs::hard_link(&lfm, dir.config_toml()).unwrap();
        let place = elsewhere(&scratch);
        let about = About {
            server_id: Some(server_id),
            library_id: Some(library_id),
            server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
            library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
        };
        let err = Backups::new(Some(place))
            .take(&dir, AT, BackupReason::OnDemand, about)
            .unwrap_err();
        assert!(
            matches!(err, BackupError::Io { doing: "copy", .. }),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn backup_symlinked_config_toml_rejects_lastfm_alias() {
        use std::os::unix::fs::symlink;

        let scratch = Scratch::new();
        let dir = data(&scratch);
        let (server_id, library_id) = with_library(&dir);
        let external = scratch.path().join("dotfiles-config.toml");
        std::fs::write(&external, "log_level = \"debug\"\n").unwrap();
        symlink(&external, dir.config_toml()).unwrap();

        let place = elsewhere(&scratch);
        let about = About {
            server_id: Some(server_id),
            library_id: Some(library_id),
            server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
            library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
        };
        let taken = Backups::new(Some(place.clone()))
            .take(&dir, AT, BackupReason::OnDemand, about)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(taken.path.join("config.toml")).unwrap(),
            "log_level = \"debug\"\n"
        );

        // Reject symlink from lastfm.env -> config.toml as well as config.toml -> lastfm.env.
        symlink(dir.config_toml(), dir.root().join("lastfm.env")).unwrap();
        let err = Backups::new(Some(place))
            .take(&dir, AT + 1_000, BackupReason::OnDemand, about)
            .unwrap_err();
        assert!(
            matches!(err, BackupError::Io { doing: "copy", .. }),
            "{err}"
        );
    }

    #[test]
    fn backup_omits_credential_config_toml() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let (server_id, library_id) = with_library(&dir);
        let place = elsewhere(&scratch);
        let about = About {
            server_id: Some(server_id),
            library_id: Some(library_id),
            server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
            library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
        };
        let mut t = AT;
        let oversized = "# comment\n".repeat(120_000);
        for bad_cfg in [
            b"SCROBL_API_KEY = \"k\"\nSCROBL_API_SECRET = \"s\"\n".as_slice(),
            b"[transcode_profiles]\n\"\\u0053CROBL_API_KEY\" = \"k\"\n".as_slice(),
            b"[transcode_profiles]\nenv = [\"SCROBL_API_SECRET=invented\"]\n".as_slice(),
            b"log_level = \"info\" # Set SCROBL_API_KEY in lastfm.env\n".as_slice(),
            b"# SCROBL_API_KEY = \"secret\"\nlog_level = \"info\"\n".as_slice(),
            b"log_level = \"info\"\n# \"\\u0053CROBL_API_SECRET\" = \"invented-value\"\n"
                .as_slice(),
            b"log_level = \"verbose\"\n".as_slice(),
            b"\xff\xfe".as_slice(),
            oversized.as_bytes(),
        ] {
            std::fs::write(dir.config_toml(), bad_cfg).unwrap();
            for reason in [BackupReason::OnDemand, BackupReason::BeforeMigration] {
                t += 1_000;
                let taken = Backups::new(Some(place.clone()))
                    .take(&dir, t, reason, about)
                    .unwrap();
                assert!(taken.path.join("server.db").is_file());
                assert!(taken.path.join("library.db").is_file());
                assert!(!taken.path.join("config.toml").exists());
                let readme = readme_of(&taken.path);
                assert!(readme.contains("config.toml was omitted"));
                assert!(readme.contains("RITORNEL_LASTFM_API_KEY"));
            }
        }

        let safe_cfg = "# owner comment\nlog_level = \"info\"\n";
        t += 1_000;
        std::fs::write(dir.config_toml(), safe_cfg).unwrap();
        let taken = Backups::new(Some(place))
            .take(&dir, t, BackupReason::OnDemand, about)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(taken.path.join("config.toml")).unwrap(),
            safe_cfg
        );
    }

    #[test]
    fn backup_allows_control_char_in_backup_dir() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let (server_id, library_id) = with_library(&dir);
        let place = elsewhere(&scratch);
        let about = About {
            server_id: Some(server_id),
            library_id: Some(library_id),
            server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
            library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
        };
        let del_dir = place.join("archive\x7f");
        let escaped = del_dir
            .to_str()
            .unwrap()
            .replace('\\', "\\\\")
            .replace('\x7f', "\\u007f");
        let cfg = format!("# note\nbackup_dir = \"{escaped}\"\n");
        assert_eq!(
            crate::config::allows_backup_copy(dir.root(), &cfg),
            Some(true)
        );
        std::fs::write(dir.config_toml(), &cfg).unwrap();
        let taken = Backups::new(Some(place))
            .take(&dir, AT, BackupReason::OnDemand, about)
            .unwrap();
        let copied = std::fs::read_to_string(taken.path.join("config.toml")).unwrap();
        assert_eq!(copied, cfg);
        assert!(toml::from_str::<toml::Value>(&copied).is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn non_utf8_canonical_target_is_omitted_from_manifest_and_not_pruned() {
        use std::os::unix::ffi::OsStrExt;
        let scratch = Scratch::new();
        let target = scratch
            .path()
            .join(std::ffi::OsStr::from_bytes(b"data-\xff"));
        std::fs::create_dir_all(&target).unwrap();
        let link = scratch.path().join("data-link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let dir = DataDir::prepare(link).unwrap();
        let store = ServerStore::open(&dir.server_db(), Arc::new(SystemClock), Arc::new(OsEntropy))
            .unwrap();
        store.ensure_identity("desk").unwrap();
        let (server_id, library_id) = with_library(&dir);
        let place = elsewhere(&scratch);
        let about = About {
            server_id: Some(server_id),
            library_id: Some(library_id),
            server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
            library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
        };
        let (pre, _) = write(&dir, &place, AT, BackupReason::BeforeMigration, about).unwrap();
        assert!(pre.path.join("backup.json").is_file());
        std::fs::write(
            place.join(OWNER_FILE),
            format!("{}\n", dir.root().display()),
        )
        .unwrap();
        let taken = Backups::new(Some(place.clone()))
            .take(&dir, AT + 1_000, BackupReason::OnDemand, about)
            .unwrap();
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(taken.path.join("backup.json")).unwrap())
                .unwrap();
        assert!(raw.get("from").is_some());
        assert!(raw.get("canonicalFrom").is_none());
        assert_eq!(taken_from(&taken.path).unwrap().1, dir.root());
        assert_eq!(prune(&place, dir.root(), about, 0, None).unwrap(), 0);
        assert!(taken.path.is_dir());
    }

    #[test]
    fn on_demand_backup_refuses_missing_server_identity() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let place = elsewhere(&scratch);
        let srv = rusqlite::Connection::open(dir.server_db()).unwrap();
        srv.execute("DELETE FROM server_identity", []).unwrap();
        drop(srv);
        let err = Backups::new(Some(place))
            .take(&dir, AT, BackupReason::OnDemand, About::default())
            .unwrap_err();
        assert!(matches!(err, BackupError::Copy("server.db", _)), "{err:?}");
    }

    #[test]
    fn on_demand_backup_refuses_server_identity_mismatch() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let place = elsewhere(&scratch);
        let wrong = About {
            server_id: Some(Id::from_bytes([0x99; 16])),
            ..About::default()
        };
        let err = Backups::new(Some(place))
            .take(&dir, AT, BackupReason::OnDemand, wrong)
            .unwrap_err();
        assert!(matches!(err, BackupError::Copy("server.db", _)), "{err:?}");
    }

    #[test]
    fn on_demand_backup_skips_foreign_library_db_when_unassigned() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let server_id = Id::from_bytes([0x11; 16]);
        let _foreign_library = with_library(&dir);
        let srv = rusqlite::Connection::open(dir.server_db()).unwrap();
        srv.execute(
            "UPDATE server_identity
             SET server_uuid = ?1, role = 'unassigned', library_uuid = NULL
             WHERE id = 1",
            [server_id.as_bytes().as_slice()],
        )
        .unwrap();
        drop(srv);
        let place = elsewhere(&scratch);
        let about = About {
            server_id: Some(server_id),
            library_id: None,
            server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
            library_schema: None,
        };
        let taken = Backups::new(Some(place))
            .take(&dir, AT, BackupReason::OnDemand, about)
            .unwrap();
        assert!(taken.path.join("server.db").is_file());
        assert!(!taken.path.join("library.db").exists());
        let manifest = manifest_of(&taken.path);
        assert!(manifest["libraryId"].is_null());
        assert!(
            !manifest["digests"]
                .as_object()
                .unwrap()
                .contains_key("library.db")
        );

        #[cfg(unix)]
        {
            std::fs::remove_file(dir.library_db()).unwrap();
            std::os::unix::fs::symlink(dir.library_db(), dir.library_db()).unwrap();
            let place2 = scratch.path().join("elsewhere-2");
            std::fs::create_dir(&place2).unwrap();
            let taken2 = Backups::new(Some(place2))
                .take(&dir, AT + 1_000, BackupReason::OnDemand, About::default())
                .unwrap();
            assert!(!taken2.path.join("library.db").exists());
        }
    }

    #[test]
    fn on_demand_backup_for_linked_satellite_omits_hub_library_db_and_stray_file() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let (server_id, _) = with_library(&dir);
        let _ = std::fs::remove_file(dir.library_db());
        let hub_library_id = Id::from_bytes([0x33; 16]);
        let srv = rusqlite::Connection::open(dir.server_db()).unwrap();
        srv.execute(
            "UPDATE server_identity SET role = 'satellite', library_uuid = ?1 WHERE id = 1",
            [hub_library_id.as_bytes().as_slice()],
        )
        .unwrap();
        drop(srv);
        assert!(!dir.library_db().exists());
        let place = elsewhere(&scratch);
        let about = About {
            server_id: Some(server_id),
            library_id: None,
            server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
            library_schema: None,
        };
        let taken = Backups::new(Some(place))
            .take(&dir, AT, BackupReason::OnDemand, about)
            .unwrap();
        assert!(taken.path.join("server.db").is_file());
        assert!(!taken.path.join("library.db").exists());
        let manifest = manifest_of(&taken.path);
        assert!(manifest["libraryId"].is_null());
        assert!(
            !manifest["digests"]
                .as_object()
                .unwrap()
                .contains_key("library.db")
        );

        let stray = DataDir::new(scratch.path().join("stray-donor"));
        std::fs::create_dir_all(stray.root()).unwrap();
        let _foreign = with_library(&stray);
        std::fs::copy(stray.library_db(), dir.library_db()).unwrap();
        let place2 = scratch.path().join("elsewhere-2");
        std::fs::create_dir(&place2).unwrap();
        let taken2 = Backups::new(Some(place2))
            .take(&dir, AT + 1_000, BackupReason::OnDemand, about)
            .unwrap();
        assert!(taken2.path.join("server.db").is_file());
        assert!(!taken2.path.join("library.db").exists());
        let manifest2 = manifest_of(&taken2.path);
        assert!(manifest2["libraryId"].is_null());
    }

    #[test]
    fn on_demand_backup_refuses_missing_library_identity() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let (server_id, library_id) = with_library(&dir);
        let lib = rusqlite::Connection::open(dir.library_db()).unwrap();
        lib.execute_batch(
            "PRAGMA writable_schema = ON;
             UPDATE sqlite_schema
             SET sql = replace(sql, 'NOT NULL', '')
             WHERE name = 'library_meta' AND type = 'table';
             PRAGMA writable_schema = RESET;
             UPDATE library_meta SET library_uuid = NULL WHERE id = 1;",
        )
        .unwrap();
        drop(lib);
        let place = elsewhere(&scratch);
        let about = About {
            server_id: Some(server_id),
            library_id: Some(library_id),
            server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
            library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
        };
        let err = Backups::new(Some(place))
            .take(&dir, AT, BackupReason::OnDemand, about)
            .unwrap_err();
        assert!(matches!(err, BackupError::Copy("library.db", _)), "{err:?}");
    }

    #[test]
    fn online_backup_captures_committed_wal_under_active_writer() {
        use ritornel_engine::backup::{OnlineLibraryBackup, copy_online_library};
        let scratch = Scratch::new();
        let dir = data(&scratch);
        with_library(&dir);
        let writer = rusqlite::Connection::open(dir.library_db()).unwrap();
        writer
            .execute(
                "INSERT INTO library_setting (key, value_json, rev)
                 VALUES ('k1', '\"committed\"', 1)",
                [],
            )
            .unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        writer
            .execute(
                "INSERT INTO library_setting (key, value_json, rev)
                 VALUES ('k2', '\"uncommitted\"', 2)",
                [],
            )
            .unwrap();

        let copy1 = scratch.path().join("copy1.db");
        assert!(matches!(
            copy_online_library(&dir.library_db(), &copy1, AT).unwrap(),
            OnlineLibraryBackup::Copied(..)
        ));
        let c1 = rusqlite::Connection::open(&copy1).unwrap();
        let count1: i64 = c1
            .query_row(
                "SELECT count(*) FROM library_setting WHERE key IN ('k1', 'k2')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count1, 1);
        drop(c1);

        writer.execute_batch("COMMIT").unwrap();
        let copy2 = scratch.path().join("copy2.db");
        assert!(matches!(
            copy_online_library(&dir.library_db(), &copy2, AT + 1_000).unwrap(),
            OnlineLibraryBackup::Copied(..)
        ));
        let c2 = rusqlite::Connection::open(&copy2).unwrap();
        let count2: i64 = c2
            .query_row(
                "SELECT count(*) FROM library_setting WHERE key IN ('k1', 'k2')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count2, 2);
    }

    #[test]
    fn backup_returns_settling_and_records_snapshot_library_meta_versions() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let (server_id, library_id) = with_library(&dir);
        let place = elsewhere(&scratch);
        let about = About {
            server_id: Some(server_id),
            library_id: Some(library_id),
            server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
            library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
        };
        let conn = rusqlite::Connection::open(dir.library_db()).unwrap();
        conn.execute(
            "UPDATE library_meta SET catalog_revision = catalog_revision + 1 WHERE id = 1",
            [],
        )
        .unwrap();
        assert!(matches!(
            Backups::new(Some(place.clone())).take(&dir, AT, BackupReason::OnDemand, about),
            Err(BackupError::Settling)
        ));
        conn.execute(
            "UPDATE library_meta
             SET catalog_revision = projected_catalog_revision,
                 derived_schema_version = ?1
             WHERE id = 1",
            [ritornel_engine::DERIVED_SCHEMA_VERSION + 1],
        )
        .unwrap();
        assert!(matches!(
            Backups::new(Some(place.clone())).take(&dir, AT + 500, BackupReason::OnDemand, about),
            Err(BackupError::Settling)
        ));
        conn.execute(
            "UPDATE library_meta
             SET catalog_revision = projected_catalog_revision,
                 derived_schema_version = ?1,
                 normalizer_version = 9
             WHERE id = 1",
            [ritornel_engine::DERIVED_SCHEMA_VERSION],
        )
        .unwrap();
        drop(conn);
        let taken = Backups::new(Some(place))
            .take(&dir, AT + 1_000, BackupReason::OnDemand, about)
            .unwrap();
        let manifest = manifest_of(&taken.path);
        assert_eq!(
            manifest["schemas"]["derivedSchema"],
            ritornel_engine::DERIVED_SCHEMA_VERSION
        );
        assert_eq!(manifest["schemas"]["normalizer"], 9);
        assert_eq!(
            manifest["schemas"]["producer"]["normalizer"],
            ritornel_engine::NORMALIZER_VERSION
        );
    }

    #[test]
    fn pruning_ignores_invalid_digest_format() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let (server_id, library_id) = with_library(&dir);
        let place = elsewhere(&scratch);
        let about = About {
            server_id: Some(server_id),
            library_id: Some(library_id),
            server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
            library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
        };
        let older = Backups::new(Some(place.clone()))
            .take(&dir, AT, BackupReason::OnDemand, about)
            .unwrap();
        let malformed = Backups::new(Some(place.clone()))
            .take(&dir, AT + 1_000, BackupReason::OnDemand, about)
            .unwrap();
        let newest = Backups::new(Some(place.clone()))
            .take(&dir, AT + 2_000, BackupReason::OnDemand, about)
            .unwrap();
        let mut bad_json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(malformed.path.join("backup.json")).unwrap())
                .unwrap();
        bad_json["digests"]["server.db"] = serde_json::json!("not-hex");
        std::fs::write(
            malformed.path.join("backup.json"),
            serde_json::to_vec(&bad_json).unwrap(),
        )
        .unwrap();
        let subdir = open_root_subdir(&malformed.path).unwrap();
        let bad_name = malformed.path.file_name().unwrap().to_str().unwrap();
        assert!(
            validate_backup_dir(&subdir, &resolved(dir.root()), about, bad_name)
                .unwrap()
                .is_none()
        );
        // Keeping 2 valid backups must keep both `newest` and `older`, and leave `malformed`
        // untouched.
        assert_eq!(
            prune(&place, dir.root(), about, 2, Some(&newest.path)).unwrap(),
            0
        );
        assert!(older.path.is_dir());
        assert!(malformed.path.is_dir());
        assert!(newest.path.is_dir());

        // `includesDerivedTables: false` and non-timestamped folders (`ritornel-backup-keep`) are
        // never pruned.
        let mut durable_only = serde_json::from_slice::<serde_json::Value>(
            &std::fs::read(older.path.join("backup.json")).unwrap(),
        )
        .unwrap();
        durable_only["includesDerivedTables"] = serde_json::json!(false);
        std::fs::write(
            older.path.join("backup.json"),
            serde_json::to_vec(&durable_only).unwrap(),
        )
        .unwrap();
        let manual = place.join("ritornel-backup-keep");
        copy_all(&newest.path, &manual);
        let utf8_dir = place.join("ritornel-backup-2025-01-01-00000é");
        copy_all(&newest.path, &utf8_dir);
        let bad_dirs: Vec<_> = ["-1", "-02", "-+2"]
            .into_iter()
            .map(|suf| {
                let p = place.join(format!("ritornel-backup-{}{suf}", stamp(newest.at_ms)));
                copy_all(&newest.path, &p);
                p
            })
            .collect();
        let wrong_ts = place.join("ritornel-backup-2020-01-01-000000");
        copy_all(&newest.path, &wrong_ts);
        assert_eq!(
            prune(&place, dir.root(), about, 0, Some(&newest.path)).unwrap(),
            0
        );
        assert!(older.path.is_dir());
        assert!(manual.is_dir());
        assert!(utf8_dir.is_dir());
        for p in &bad_dirs {
            assert!(p.is_dir());
        }
        assert!(wrong_ts.is_dir());
    }

    #[test]
    fn on_demand_backup_refuses_empty_migration_ledger() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let (server_id, library_id) = with_library(&dir);
        let place = elsewhere(&scratch);
        let about = About {
            server_id: Some(server_id),
            library_id: Some(library_id),
            server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
            library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
        };
        let lib = rusqlite::Connection::open(dir.library_db()).unwrap();
        lib.execute_batch(
            "DROP TRIGGER IF EXISTS schema_migration_no_delete;
             DELETE FROM schema_migration;",
        )
        .unwrap();
        drop(lib);
        let err = Backups::new(Some(place))
            .take(&dir, AT, BackupReason::OnDemand, about)
            .unwrap_err();
        assert!(matches!(err, BackupError::Copy("library.db", _)), "{err:?}");
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_backups_dir_prunes() {
        use std::os::unix::fs::symlink;

        let scratch = Scratch::new();
        let dir = data(&scratch);
        let (server_id, library_id) = with_library(&dir);
        let real_place = scratch.path().join("real-backups");
        std::fs::create_dir(&real_place).unwrap();
        let link_place = scratch.path().join("link-backups");
        symlink(&real_place, &link_place).unwrap();
        let about = About {
            server_id: Some(server_id),
            library_id: Some(library_id),
            server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
            library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
        };
        for i in 0..=31i64 {
            Backups::new(Some(link_place.clone()))
                .take(&dir, AT + i * 1_000, BackupReason::OnDemand, about)
                .unwrap();
        }
        let kept = std::fs::read_dir(&real_place)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("ritornel-backup-"))
            })
            .count();
        assert_eq!(kept, 30);
    }

    #[cfg(unix)]
    #[test]
    fn pruning_rejects_child_symlink_and_fifo_without_blocking() {
        use std::os::unix::fs::symlink;

        let scratch = Scratch::new();
        let dir = data(&scratch);
        let (server_id, library_id) = with_library(&dir);
        let place = elsewhere(&scratch);
        let about = About {
            server_id: Some(server_id),
            library_id: Some(library_id),
            server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
            library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
        };
        let taken = Backups::new(Some(place.clone()))
            .take(&dir, AT, BackupReason::OnDemand, about)
            .unwrap();

        let outside = scratch.path().join("outside.txt");
        std::fs::write(&outside, b"outside").unwrap();
        let sym_name = format!("ritornel-backup-{}-2", stamp(taken.at_ms));
        let copy_sym = place.join(&sym_name);
        copy_all(&taken.path, &copy_sym);
        std::fs::remove_file(copy_sym.join("README.txt")).unwrap();
        symlink(&outside, copy_sym.join("README.txt")).unwrap();
        let subdir_sym = open_subdir_no_follow(&place, &sym_name).unwrap();
        assert!(
            validate_backup_dir(&subdir_sym, &resolved(dir.root()), about, &sym_name)
                .unwrap()
                .is_none()
        );

        let fifo_name = format!("ritornel-backup-{}-3", stamp(taken.at_ms));
        let copy_fifo = place.join(&fifo_name);
        copy_all(&taken.path, &copy_fifo);
        std::fs::remove_file(copy_fifo.join("backup.json")).unwrap();
        let status = std::process::Command::new("mkfifo")
            .arg(copy_fifo.join("backup.json"))
            .status()
            .unwrap();
        assert!(status.success());
        let subdir_fifo = open_subdir_no_follow(&place, &fifo_name).unwrap();
        assert!(
            validate_backup_dir(&subdir_fifo, &resolved(dir.root()), about, &fifo_name)
                .unwrap()
                .is_none()
        );

        assert_eq!(
            prune(&place, dir.root(), about, 0, Some(&taken.path)).unwrap(),
            0
        );
        assert_eq!(std::fs::read(&outside).unwrap(), b"outside");
        assert!(copy_sym.is_dir());
        assert!(copy_fifo.is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn unix_socket_backup_json_candidate_is_skipped_and_older_backup_pruned() {
        use std::os::unix::net::UnixListener;

        let scratch = Scratch::new();
        let dir = data(&scratch);
        let (server_id, library_id) = with_library(&dir);
        let about = About {
            server_id: Some(server_id),
            library_id: Some(library_id),
            server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
            library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
        };
        let place_dir = tempfile::Builder::new()
            .prefix("rb")
            .tempdir_in("/tmp")
            .unwrap();
        let place = place_dir.path().to_path_buf();
        let older = Backups::new(Some(place.clone()))
            .take(&dir, AT, BackupReason::OnDemand, about)
            .unwrap();
        let newest = Backups::new(Some(place.clone()))
            .take(&dir, AT + 2_000, BackupReason::OnDemand, about)
            .unwrap();

        let sock_name = format!("ritornel-backup-{}-2", stamp(AT + 1_000));
        let copy_sock = place.join(&sock_name);
        copy_all(&older.path, &copy_sock);
        let sock_path = copy_sock.join("backup.json");
        std::fs::remove_file(&sock_path).unwrap();
        let _listener = UnixListener::bind(&sock_path).unwrap();
        let subdir_sock = open_subdir_no_follow(&place, &sock_name).unwrap();
        assert!(
            validate_backup_dir(&subdir_sock, &resolved(dir.root()), about, &sock_name)
                .unwrap()
                .is_none()
        );

        let removed = prune(&place, dir.root(), about, 0, Some(&newest.path)).unwrap();
        assert_eq!(removed, 1);
        assert!(!older.path.exists());
        assert!(copy_sock.is_dir());
        assert!(newest.path.is_dir());
    }

    #[test]
    fn pruning_allows_os_metadata_files() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let (server_id, library_id) = with_library(&dir);
        let place = elsewhere(&scratch);
        let about = About {
            server_id: Some(server_id),
            library_id: Some(library_id),
            server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
            library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
        };
        let b0 = Backups::new(Some(place.clone()))
            .take(&dir, AT, BackupReason::OnDemand, about)
            .unwrap();
        let b1 = Backups::new(Some(place.clone()))
            .take(&dir, AT + 1_000, BackupReason::OnDemand, about)
            .unwrap();
        let b2 = Backups::new(Some(place.clone()))
            .take(&dir, AT + 2_000, BackupReason::OnDemand, about)
            .unwrap();
        let b3 = Backups::new(Some(place.clone()))
            .take(&dir, AT + 3_000, BackupReason::OnDemand, about)
            .unwrap();

        std::fs::write(b0.path.join(".DS_Store"), b"finder").unwrap();
        std::fs::write(b1.path.join("Thumbs.db"), b"explorer").unwrap();
        std::fs::write(b2.path.join("Desktop.ini"), b"[.ShellClassInfo]\n").unwrap();

        for backup in [&b0, &b1, &b2] {
            let subdir = open_root_subdir(&backup.path).unwrap();
            let name = backup.path.file_name().unwrap().to_str().unwrap();
            assert!(
                validate_backup_dir(&subdir, &resolved(dir.root()), about, name)
                    .unwrap()
                    .is_some(),
                "{name} should validate with benign OS metadata"
            );
        }

        // Keeping 2 keeps b3 (excluded) and b2 (which has Desktop.ini, proving
        // it still counts toward `keep`) while pruning b0 (.DS_Store) and b1 (Thumbs.db).
        assert_eq!(
            prune(&place, dir.root(), about, 2, Some(&b3.path)).unwrap(),
            2
        );
        assert!(!b0.path.exists());
        assert!(!b1.path.exists());
        assert!(b2.path.is_dir());
        assert!(b3.path.is_dir());

        // Pruning down to 1 removes b2 cleanly along with Desktop.ini.
        assert_eq!(
            prune(&place, dir.root(), about, 1, Some(&b3.path)).unwrap(),
            1
        );
        assert!(!b2.path.exists());
        assert!(b3.path.is_dir());

        // Missing a required file is still refused even when `.DS_Store` keeps
        // the total file count equal to `manifest.files.len() + 2`.
        let missing_readme_name = format!("ritornel-backup-{}-2", stamp(b3.at_ms));
        let missing_readme = place.join(&missing_readme_name);
        copy_all(&b3.path, &missing_readme);
        std::fs::remove_file(missing_readme.join("README.txt")).unwrap();
        std::fs::write(missing_readme.join(".DS_Store"), b"finder").unwrap();
        let subdir = open_subdir_no_follow(&place, &missing_readme_name).unwrap();
        assert!(
            validate_backup_dir(&subdir, &resolved(dir.root()), about, &missing_readme_name)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            prune(&place, dir.root(), about, 1, Some(&b3.path)).unwrap(),
            0
        );
        assert!(missing_readme.is_dir());
    }

    #[test]
    fn pruning_refuses_unknown_file_or_non_regular_os_metadata() {
        let scratch = Scratch::new();
        let dir = data(&scratch);
        let (server_id, library_id) = with_library(&dir);
        let place = elsewhere(&scratch);
        let about = About {
            server_id: Some(server_id),
            library_id: Some(library_id),
            server_schema: Some(ritornel_engine::SERVER_SCHEMA_VERSION),
            library_schema: Some(ritornel_engine::LIBRARY_SCHEMA_VERSION),
        };
        let older = Backups::new(Some(place.clone()))
            .take(&dir, AT, BackupReason::OnDemand, about)
            .unwrap();
        let newest = Backups::new(Some(place.clone()))
            .take(&dir, AT + 1_000, BackupReason::OnDemand, about)
            .unwrap();

        // Unknown regular file alongside `.DS_Store` is refused.
        let unknown_name = format!("ritornel-backup-{}-2", stamp(older.at_ms));
        let unknown_dir = place.join(&unknown_name);
        copy_all(&older.path, &unknown_dir);
        std::fs::write(unknown_dir.join(".DS_Store"), b"finder").unwrap();
        std::fs::write(unknown_dir.join("notes.txt"), b"keep me").unwrap();
        let subdir = open_subdir_no_follow(&place, &unknown_name).unwrap();
        assert!(
            validate_backup_dir(&subdir, &resolved(dir.root()), about, &unknown_name)
                .unwrap()
                .is_none()
        );

        // Subdirectory (even named `.DS_Store`) is refused.
        let sub_name = format!("ritornel-backup-{}-3", stamp(older.at_ms));
        let sub_dir = place.join(&sub_name);
        copy_all(&older.path, &sub_dir);
        std::fs::create_dir(sub_dir.join(".DS_Store")).unwrap();
        let subdir = open_subdir_no_follow(&place, &sub_name).unwrap();
        assert!(
            validate_backup_dir(&subdir, &resolved(dir.root()), about, &sub_name)
                .unwrap()
                .is_none()
        );

        // Symlink named `.DS_Store` is refused on Unix.
        #[cfg(unix)]
        let (sym_dir, outside) = {
            use std::os::unix::fs::symlink;
            let outside = scratch.path().join("outside-meta.txt");
            std::fs::write(&outside, b"outside").unwrap();
            let sym_name = format!("ritornel-backup-{}-4", stamp(older.at_ms));
            let sym_dir = place.join(&sym_name);
            copy_all(&older.path, &sym_dir);
            symlink(&outside, sym_dir.join(".DS_Store")).unwrap();
            let subdir = open_subdir_no_follow(&place, &sym_name).unwrap();
            assert!(
                validate_backup_dir(&subdir, &resolved(dir.root()), about, &sym_name)
                    .unwrap()
                    .is_none()
            );
            (sym_dir, outside)
        };

        // Only `older` is pruned; all three invalid copies remain untouched.
        assert_eq!(
            prune(&place, dir.root(), about, 1, Some(&newest.path)).unwrap(),
            1
        );
        assert!(!older.path.exists());
        assert!(newest.path.is_dir());
        assert_eq!(
            std::fs::read(unknown_dir.join("notes.txt")).unwrap(),
            b"keep me"
        );
        assert!(sub_dir.join(".DS_Store").is_dir());
        #[cfg(unix)]
        {
            assert!(sym_dir.is_dir());
            assert_eq!(std::fs::read(&outside).unwrap(), b"outside");
        }
    }
}
