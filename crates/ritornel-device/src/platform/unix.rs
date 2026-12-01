//! What every Unix shares: folders opened relative to one another, and what
//! `statvfs` says of a volume.

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, Stat, fstat, fstatvfs, fsync, mkdirat, open, openat,
    renameat, stat, statat, unlinkat,
};
use rustix::io::Errno;

use super::{Entry, Kind, not_plain};
use crate::Storage;

/// A folder, open. What is in it is reached relative to it and never by a
/// path from elsewhere, so a folder above it that is renamed or replaced by
/// a link meanwhile changes nothing.
#[derive(Debug)]
pub(crate) struct Folder(pub(super) OwnedFd);

const INTO: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC);

/// A link met is no system failure: it is what is never followed.
fn plain(error: Errno) -> io::Error {
    match error {
        Errno::LOOP | Errno::NOTDIR => not_plain(),
        other => other.into(),
    }
}

// The fields' types differ from one Unix to another.
#[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
fn entry(stat: &Stat) -> Entry {
    let kind = match FileType::from_raw_mode(stat.st_mode) {
        FileType::RegularFile => Kind::File,
        FileType::Directory => Kind::Folder,
        _ => Kind::Other,
    };
    Entry {
        kind,
        bytes: u64::try_from(stat.st_size).unwrap_or(0),
        modified_ms: (stat.st_mtime as i64)
            .checked_mul(1000)
            .map(|ms| ms + (stat.st_mtime_nsec as i64) / 1_000_000),
    }
}

/// Which folder this is: its filesystem and its place on it.
// The fields' types differ from one Unix to another.
#[allow(clippy::unnecessary_cast)]
fn id(stat: &Stat) -> (u64, u64) {
    (stat.st_dev as u64, stat.st_ino as u64)
}

impl Folder {
    /// The same folder, open once more.
    pub(crate) fn again(&self) -> io::Result<Self> {
        Ok(Self(self.0.try_clone()?))
    }

    /// Whether this is still the folder at `path`. A volume taken away, or
    /// another mounted in its place, is not.
    pub(crate) fn is_at(&self, path: &Path) -> bool {
        match (fstat(&self.0), stat(path)) {
            (Ok(mine), Ok(there)) => id(&mine) == id(&there),
            _ => false,
        }
    }

    /// How much room the volume it is on has.
    pub(crate) fn storage(&self) -> io::Result<Storage> {
        let disk = fstatvfs(&self.0)?;
        let cluster = disk.f_frsize.max(1);
        Ok(Storage {
            total_bytes: disk.f_blocks.saturating_mul(cluster),
            free_bytes: disk.f_bavail.saturating_mul(cluster),
            cluster_bytes: cluster,
        })
    }

    /// Opens the folder at `root`, following it if it is a link, as it was
    /// given.
    pub(crate) fn root(root: &Path) -> io::Result<Self> {
        Ok(Self(open(root, INTO, Mode::empty())?))
    }

    pub(crate) fn folder(&self, name: &str) -> io::Result<Self> {
        openat(&self.0, name, INTO | OFlags::NOFOLLOW, Mode::empty())
            .map(Self)
            .map_err(plain)
    }

    /// The folder `name`, made if it is not there.
    pub(crate) fn make(&self, name: &str) -> io::Result<Self> {
        match mkdirat(&self.0, name, Mode::from_raw_mode(0o777)) {
            Ok(()) | Err(Errno::EXIST) => self.folder(name),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn describe(&self, name: &str) -> io::Result<Entry> {
        Ok(entry(&statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW)?))
    }

    /// Opens a plain file to read.
    pub(crate) fn read(&self, name: &str) -> io::Result<File> {
        // Without blocking, so that a pipe is refused and not waited on.
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let file = openat(&self.0, name, flags, Mode::empty()).map_err(plain)?;
        if entry(&fstat(&file)?).kind != Kind::File {
            return Err(not_plain());
        }
        Ok(File::from(file))
    }

    /// Makes a file that is not there yet.
    pub(crate) fn create(&self, name: &str) -> io::Result<File> {
        let flags =
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let file = openat(&self.0, name, flags, Mode::from_raw_mode(0o666)).map_err(plain)?;
        Ok(File::from(file))
    }

    /// Renames a file, in place of one that has that name.
    pub(crate) fn rename_over(&self, name: &str, to: &Self, new: &str) -> io::Result<()> {
        Ok(renameat(&self.0, name, &to.0, new)?)
    }

    pub(crate) fn remove(&self, name: &str) -> io::Result<()> {
        Ok(unlinkat(&self.0, name, AtFlags::empty())?)
    }

    /// Removes a folder, which must be empty.
    pub(crate) fn remove_folder(&self, name: &str) -> io::Result<()> {
        Ok(unlinkat(&self.0, name, AtFlags::REMOVEDIR)?)
    }

    /// Whether nothing is in the folder, read no further than the first
    /// thing that is.
    pub(crate) fn is_empty(&self) -> io::Result<bool> {
        for item in Dir::read_from(&self.0)? {
            if ![&b"."[..], b".."].contains(&item?.file_name().to_bytes()) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Everything in the folder. What goes while it is read is left out.
    pub(crate) fn list(&self, stopped: &dyn Fn() -> bool) -> io::Result<Vec<(OsString, Entry)>> {
        let mut found = Vec::new();
        for item in Dir::read_from(&self.0)? {
            if stopped() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let item = item?;
            let name = item.file_name();
            if [&b"."[..], b".."].contains(&name.to_bytes()) {
                continue;
            }
            match statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => found.push((
                    std::ffi::OsStr::from_bytes(name.to_bytes()).to_owned(),
                    entry(&stat),
                )),
                Err(Errno::NOENT) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(found)
    }

    /// Waits until what the folder lists is on the disk, where the
    /// filesystem can be asked.
    pub(crate) fn sync(&self) -> io::Result<()> {
        match fsync(&self.0) {
            Ok(()) | Err(Errno::INVAL | Errno::NOTSUP | Errno::BADF) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

/// Makes `link` a symbolic link to `target`.
#[cfg(test)]
pub(crate) fn link(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).unwrap();
}
