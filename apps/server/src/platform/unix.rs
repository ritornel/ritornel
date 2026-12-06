//! What every Unix shares: files closed to others by their mode, a lock on
//! the whole file, free space from `statvfs`, and SIGINT and SIGTERM.

use std::fs::{DirBuilder, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

use tokio::runtime::Runtime;

use crate::Error;
use crate::error::io_error;
use crate::serve::Stop;

/// The mode of a file that only its owner may read or write.
const OWNER_ONLY: u32 = 0o600;

/// Creates the folder at `path`, and those above it that are missing, with
/// mode `0700`. A folder that is there already is left as it is.
pub(crate) fn create_private_dir(path: &Path) -> Result<(), Error> {
    use std::os::unix::fs::DirBuilderExt;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(io_error("create", path))
}

/// Creates the one folder at `path`, with mode `0700`, and fails if it is
/// there already: two writers never share it. Its parent must be there.
pub(crate) fn create_new_private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    DirBuilder::new().mode(0o700).create(path)
}

/// Syncs the folder at `path`, so that the names made, renamed or removed
/// in it survive a loss of power.
pub(crate) fn sync_dir(path: &Path) -> std::io::Result<()> {
    File::open(path)?.sync_all()
}

/// A path as it is shown and written down: as it is, on Unix, where
/// `canonicalize` adds nothing to it.
pub(crate) fn plain_path(path: &Path) -> PathBuf {
    path.to_owned()
}

/// Puts the whole file at `from` at `to` too, only if nothing is at `to`,
/// and at once: a hard link, which no one sees half made, and which fails
/// if something is there. The name `from` is then let go. A caller that
/// needs the new name to survive a loss of power syncs the folder after.
pub(crate) fn rename_new_file(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::hard_link(from, to)?;
    let _ = std::fs::remove_file(from);
    Ok(())
}

/// Whether [`rename_new_file`] failed because the disk has no hard
/// links, such as FAT or exFAT, rather than for what any file may fail.
pub(crate) fn no_hard_links(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::Unsupported
            | std::io::ErrorKind::PermissionDenied
            | std::io::ErrorKind::CrossesDevices
    )
}

/// Renames the folder at `from` to `to`, and nothing more: a caller that
/// needs the new name to survive a loss of power syncs the folder that
/// holds it after ([`sync_dir`]), as `backup::publish` does.
pub(crate) fn rename_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::rename(from, to)
}

/// Returns whether an opened `file` and link-resolved `other` share the same underlying inode.
pub(crate) fn same_opened_file(file: &File, other: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let ma = file.metadata()?;
    let mb = match std::fs::metadata(other) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    Ok(ma.dev() == mb.dev() && ma.ino() == mb.ino())
}

/// Replaces `to` (which is missing or an empty directory) with `from`.
pub(crate) fn replace_empty_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::rename(from, to)
}

/// Applies target directory access rules onto a staging directory before staging secrets.
pub(crate) fn copy_dir_security(_from_target: &Path, _to_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

pub(crate) fn open_lock_file_no_follow(path: &Path) -> std::io::Result<File> {
    use rustix::fs::{FileType, Mode, OFlags, RawMode, fstat, open};
    let mode = Mode::from_raw_mode(OWNER_ONLY as RawMode);
    let fd = open(
        path,
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        mode,
    )
    .map_err(std::io::Error::from)?;
    let st = fstat(&fd).map_err(std::io::Error::from)?;
    if FileType::from_raw_mode(RawMode::from(st.st_mode)) != FileType::RegularFile {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "lock target is not a regular file",
        ));
    }
    Ok(File::from(fd))
}

/// An opened subdirectory pinned to its directory fd.
pub(crate) struct OpenedSubdir {
    fd: std::os::fd::OwnedFd,
    id: (u64, u64),
}

impl OpenedSubdir {
    pub(crate) fn open_regular(&self, name: &str) -> std::io::Result<File> {
        use rustix::fs::{FileType, Mode, OFlags, RawMode, fstat, openat};
        let fd = openat(
            &self.fd,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)?;
        let st = fstat(&fd).map_err(std::io::Error::from)?;
        if FileType::from_raw_mode(RawMode::from(st.st_mode)) != FileType::RegularFile {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "expected regular file",
            ));
        }
        Ok(File::from(fd))
    }

    pub(crate) fn list_regular_files(&self) -> std::io::Result<Vec<String>> {
        use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, RawMode, openat, statat};
        let iter_fd = openat(
            &self.fd,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)?;
        let mut dir = Dir::read_from(&iter_fd).map_err(std::io::Error::from)?;
        let mut names = Vec::new();
        while let Some(entry) = dir.read() {
            let entry = entry.map_err(std::io::Error::from)?;
            let cname = entry.file_name();
            if cname.to_bytes() == b"." || cname.to_bytes() == b".." {
                continue;
            }
            let st =
                statat(&self.fd, cname, AtFlags::SYMLINK_NOFOLLOW).map_err(std::io::Error::from)?;
            if FileType::from_raw_mode(RawMode::from(st.st_mode)) != FileType::RegularFile {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "directory contains non-regular entry",
                ));
            }
            let s = cname.to_str().map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "non-UTF-8 entry name")
            })?;
            names.push(s.to_owned());
        }
        names.sort();
        Ok(names)
    }

    pub(crate) fn remove_verified(
        self,
        parent: &Path,
        name: &str,
        expected_files: &[String],
        delete_last: Option<&str>,
    ) -> std::io::Result<()> {
        use rustix::fs::{AtFlags, FileType, RawMode, fstat, statat, unlinkat};
        let mut files = self.list_regular_files()?;
        let mut want = expected_files.to_vec();
        want.sort();
        if files != want {
            return Err(std::io::Error::other(
                "directory contents changed before removal",
            ));
        }
        if let Some(last) = delete_last
            && let Some(pos) = files.iter().position(|f| f == last)
        {
            let tail = files.remove(pos);
            files.push(tail);
        }
        for file in &files {
            let st = statat(&self.fd, file.as_str(), AtFlags::SYMLINK_NOFOLLOW)
                .map_err(std::io::Error::from)?;
            if FileType::from_raw_mode(RawMode::from(st.st_mode)) != FileType::RegularFile {
                return Err(std::io::Error::other(format!(
                    "refusing to delete non-regular entry {file}"
                )));
            }
            unlinkat(&self.fd, file.as_str(), AtFlags::empty()).map_err(std::io::Error::from)?;
        }
        let parent_dir = open_dir(rustix::fs::CWD, parent, true)?;
        let st_fd = fstat(&self.fd).map_err(std::io::Error::from)?;
        let st_name = statat(&parent_dir.fd, name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(std::io::Error::from)?;
        if stat_id(&st_fd) != self.id
            || stat_id(&st_name) != self.id
            || FileType::from_raw_mode(RawMode::from(st_name.st_mode)) != FileType::Directory
        {
            return Err(std::io::Error::other(
                "directory identity changed before removal",
            ));
        }
        drop(self);
        unlinkat(&parent_dir.fd, name, AtFlags::REMOVEDIR).map_err(std::io::Error::from)
    }
}

fn stat_id(st: &rustix::fs::Stat) -> (u64, u64) {
    fn to_u64<T: TryInto<u64>>(v: T) -> u64 {
        v.try_into().unwrap_or(0)
    }
    (to_u64(st.st_dev), to_u64(st.st_ino))
}

fn open_dir(
    parent: impl rustix::fd::AsFd,
    name: &Path,
    follow: bool,
) -> std::io::Result<OpenedSubdir> {
    use rustix::fs::{Mode, OFlags, fstat, openat};
    let flags = OFlags::RDONLY
        | OFlags::DIRECTORY
        | if follow {
            OFlags::empty()
        } else {
            OFlags::NOFOLLOW
        };
    let fd = openat(parent, name, flags, Mode::empty()).map_err(std::io::Error::from)?;
    let st = fstat(&fd).map_err(std::io::Error::from)?;
    Ok(OpenedSubdir {
        fd,
        id: stat_id(&st),
    })
}

pub(crate) fn open_root_subdir(path: &Path) -> std::io::Result<OpenedSubdir> {
    open_dir(rustix::fs::CWD, path, true)
}

pub(crate) fn open_subdir_no_follow(parent: &Path, name: &str) -> std::io::Result<OpenedSubdir> {
    let parent_dir = open_dir(rustix::fs::CWD, parent, true)?;
    open_dir(&parent_dir.fd, Path::new(name), false)
}

/// Closes the file at `path` to everyone but the OS user: mode `0600`.
pub(crate) fn close_to_others(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(OWNER_ONLY))
}

/// Makes a file that `options` creates one only the OS user can open:
/// mode `0600`.
pub(crate) fn create_owner_only(options: &mut OpenOptions) {
    std::os::unix::fs::OpenOptionsExt::mode(options, OWNER_ONLY);
}

/// Creates a new file at `path` with mode `0600`, from before anything is
/// written to it. It fails if something is there.
pub(crate) fn create_private_file(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    create_owner_only(&mut options);
    options.open(path)
}

/// Check both files even when Last.fm is disabled or configured in the
/// environment. Only an absent secret may be skipped.
pub(crate) fn check_secret_files(root: &Path) -> Result<(), Error> {
    for name in [ritornel_contract::local::CREDENTIAL, "lastfm.env"] {
        let path = root.join(name);
        match std::fs::metadata(&path) {
            Ok(meta) => check_secret_mode(&path, &meta)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error("inspect", &path)(error)),
        }
    }
    Ok(())
}

pub(crate) fn check_secret(path: &Path, file: &File) -> Result<(), Error> {
    check_secret_mode(path, &file.metadata().map_err(io_error("inspect", path))?)
}

fn check_secret_mode(path: &Path, meta: &std::fs::Metadata) -> Result<(), Error> {
    use std::os::unix::fs::PermissionsExt;
    if !meta.is_file() {
        return Err(Error::Credential(format!(
            "cannot use {}: must be a regular file",
            safe_path(path)
        )));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        let argument = shell_path(path);
        return Err(Error::Credential(format!(
            "cannot use {}: group or other users have access; run: chmod 600 {argument}",
            safe_path(path)
        )));
    }
    Ok(())
}

/// Escapes control characters so error messages remain a single line.
fn safe_path(path: &Path) -> String {
    let mut out = String::new();
    for ch in path.to_string_lossy().chars() {
        if ch.is_control() {
            out.extend(ch.escape_default());
        } else {
            out.push(ch);
        }
    }
    out
}

/// Quote the path for the shell, including paths with a quote in them.
/// For non-text or control bytes use printf so the command fits on one line.
fn shell_path(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    if let Some(text) = path.to_str().filter(|s| !s.chars().any(char::is_control)) {
        return format!("'{}'", text.replace('\'', "'\\''"));
    }
    let octal: String = path
        .as_os_str()
        .as_bytes()
        .iter()
        .map(|b| format!("\\{b:03o}"))
        .collect();
    format!("\"$(printf '{octal}')\"")
}

/// The space left (for an unprivileged process) and total capacity on the disk
/// that holds `path`, in bytes.
pub(crate) fn disk_space(path: &Path) -> Option<(u64, u64)> {
    let disk = rustix::fs::statvfs(path).ok()?;
    let available = disk.f_bavail.checked_mul(disk.f_frsize)?;
    let total = disk.f_blocks.checked_mul(disk.f_frsize)?;
    Some((available, total))
}

/// Tries to take the lock as a server holds it, without waiting: the whole
/// file, to itself.
pub(crate) fn take_lock(file: &File) -> std::io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(source)) => Err(source),
    }
}

/// Whether the lock can be had shared: nothing but clients looking has it.
/// It is let go at once.
pub(crate) fn lock_shareable(file: &File) -> std::io::Result<bool> {
    match file.try_lock_shared() {
        Ok(()) => file.unlock().map(|()| true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(source)) => Err(source),
    }
}

/// What watches for a stop. On Unix the handlers live in the runtime, and
/// nothing is held.
#[derive(Debug)]
pub(crate) struct Signals;

impl Signals {
    /// Says the server has stopped: nothing on Unix waits for it.
    pub(crate) fn stopped(&self) {}
}

/// Sends a stop when the process gets SIGINT or SIGTERM. The handlers are in
/// place when this returns.
pub(crate) fn watch_signals(runtime: &Runtime, stop: &Sender<Stop>) -> std::io::Result<Signals> {
    use tokio::signal::unix::{SignalKind, signal};
    let _in_runtime = runtime.enter();
    for (kind, name) in [
        (SignalKind::interrupt(), "SIGINT"),
        (SignalKind::terminate(), "SIGTERM"),
    ] {
        let mut signals = signal(kind)?;
        let stop = stop.clone();
        runtime.spawn(async move {
            if signals.recv().await.is_some() {
                // The main thread has gone only if it is stopping already.
                let _ = stop.send(Stop::Signal(name));
            }
        });
    }
    Ok(Signals)
}

/// Whether only the owner can open a file or directory: the modes `0600`
/// and `0700`.
#[cfg(test)]
pub(crate) fn path_is_private(path: &Path) -> bool {
    mode(path) & 0o077 == 0
}

/// Checks that `path` exists and has no permission bit for group or others.
#[cfg(test)]
pub(crate) fn assert_private_mode(path: &Path) {
    assert!(path.exists(), "{}", path.display());
    assert!(path_is_private(path), "{}", path.display());
}

/// Opens a file to other users, as a copy that did not keep its mode might
/// be.
#[cfg(test)]
pub(crate) fn set_shared_mode(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
}

/// The permission bits of a file or directory.
#[cfg(test)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data_dir::DataDir;
    use crate::testing::Scratch;

    #[test]
    fn a_database_that_was_open_to_other_users_is_closed() {
        let scratch = Scratch::new();
        // As after a restore that did not keep modes: the directory, the
        // database and a log left beside it can all be read by anyone.
        let root = scratch.path().join("data");
        std::fs::create_dir(&root).unwrap();
        let names = [
            "server.db",
            "server.db-wal",
            "server.db-shm",
            "library.db",
            "library.db-wal",
            "library.db-shm",
        ];
        for name in names {
            std::fs::write(root.join(name), "").unwrap();
            set_shared_mode(&root.join(name));
            assert!(!path_is_private(&root.join(name)));
        }

        DataDir::prepare(root.clone()).unwrap();
        for name in names {
            assert!(path_is_private(&root.join(name)), "{name}");
        }
    }

    #[test]
    fn a_new_data_directory_has_the_modes_of_its_owner_alone() {
        let scratch = Scratch::new();
        let root = scratch.path().join("deep/inside/data");
        let dir = DataDir::prepare(root.clone()).unwrap();
        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(&dir.logs()), 0o700);
        assert_eq!(mode(&dir.server_db()), 0o600);
    }

    #[test]
    fn check_secret_files_refuses_loose_modes_and_quotes_the_fix() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;

        let scratch = Scratch::new();
        let root = scratch.path().join("Pat's data");
        std::fs::create_dir_all(&root).unwrap();

        // Missing files are fine.
        check_secret_files(&root).unwrap();

        let cred = root.join(ritornel_contract::local::CREDENTIAL);
        std::fs::write(&cred, "token\n").unwrap();
        std::fs::set_permissions(&cred, std::fs::Permissions::from_mode(0o600)).unwrap();
        check_secret_files(&root).unwrap();

        // Group-readable credential is refused on a single line with a quoted chmod command.
        std::fs::set_permissions(&cred, std::fs::Permissions::from_mode(0o640)).unwrap();
        let err = check_secret_files(&root).unwrap_err().to_string();
        assert_eq!(err.lines().count(), 1, "{err}");
        let expected_fix = format!(
            "chmod 600 '{}'",
            cred.display().to_string().replace('\'', "'\\''")
        );
        assert_eq!(
            err,
            format!(
                "cannot use {}: group or other users have access; run: {expected_fix}",
                cred.display()
            )
        );

        // Fixing credential lets check_secret_files proceed to lastfm.env.
        std::fs::set_permissions(&cred, std::fs::Permissions::from_mode(0o600)).unwrap();
        let lastfm = root.join("lastfm.env");
        std::fs::write(&lastfm, "SCROBL_API_SECRET=invented\n").unwrap();
        std::fs::set_permissions(&lastfm, std::fs::Permissions::from_mode(0o604)).unwrap();
        let err = check_secret_files(&root).unwrap_err().to_string();
        assert_eq!(err.lines().count(), 1, "{err}");
        assert_eq!(
            err,
            format!(
                "cannot use {}: group or other users have access; run: chmod 600 '{}'",
                lastfm.display(),
                lastfm.display().to_string().replace('\'', "'\\''")
            )
        );

        // A directory at a secret path is rejected without suggesting chmod 600.
        std::fs::remove_file(&lastfm).unwrap();
        std::fs::create_dir(&lastfm).unwrap();
        let err = check_secret_files(&root).unwrap_err().to_string();
        assert_eq!(err.lines().count(), 1, "{err}");
        assert!(err.contains("must be a regular file"), "{err}");
        assert!(!err.contains("chmod 600"), "{err}");

        // Control characters in paths are escaped in both the display path and the shell fix.
        let weird_dir = scratch.path().join(OsStr::from_bytes(b"a\nb"));
        std::fs::create_dir_all(&weird_dir).unwrap();
        let weird_cred = weird_dir.join(ritornel_contract::local::CREDENTIAL);
        std::fs::write(&weird_cred, "token\n").unwrap();
        std::fs::set_permissions(&weird_cred, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = check_secret_files(&weird_dir).unwrap_err().to_string();
        assert_eq!(err.lines().count(), 1, "{err}");
        assert!(err.contains(r"a\nb"), "{err}");
        assert!(err.contains("$(printf '"), "{err}");

        let weird = Path::new(OsStr::from_bytes(b"/tmp/a\nb/credential"));
        assert_eq!(
            shell_path(weird),
            "\"$(printf '\\057\\164\\155\\160\\057\\141\\012\\142\\057\\143\\162\\145\\144\\145\\156\\164\\151\\141\\154')\""
        );
    }

    #[test]
    fn a_held_lock_leaves_existing_loose_database_modes_untouched() {
        let scratch = Scratch::new();
        let root = scratch.path().join("data");
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("server.db");
        std::fs::write(&db, "").unwrap();
        set_shared_mode(&db);
        let _lock =
            crate::lock::DirLock::acquire(&root, &root.join(ritornel_contract::local::SERVER_LOCK))
                .unwrap();

        assert!(matches!(
            crate::HeldDir::take(root),
            Err(Error::InUse { .. })
        ));
        assert!(!path_is_private(&db));
    }
}
