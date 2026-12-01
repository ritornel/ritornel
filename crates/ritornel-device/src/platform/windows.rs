//! Windows: folders held open, so that none can be moved or replaced while what
//! is in it is reached by its path, and no link or junction among them.

use std::ffi::OsString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use super::{Entry, Kind, not_plain};
use crate::Storage;

pub(crate) fn bypass_cache(_file: &File) -> bool {
    false
}

/// A folder, held open so that it stays where it is: it is not shared for
/// deletion, so neither it nor a folder above it can be renamed, removed or
/// replaced by a junction while it is held, and what is reached through its
/// path is in it. The volume may still go, so every use asks first whether
/// the folder held is still the one at that path.
#[derive(Debug)]
pub(crate) struct Folder {
    held: File,
    path: PathBuf,
}

/// `FILE_LIST_DIRECTORY`, `FILE_READ_ATTRIBUTES` and `SYNCHRONIZE`.
const ACCESS: u32 = 0x1 | 0x80 | 0x0010_0000;
/// `FILE_SHARE_READ` and `FILE_SHARE_WRITE`, and not `FILE_SHARE_DELETE`.
const SHARE: u32 = 0x1 | 0x2;
/// `FILE_FLAG_BACKUP_SEMANTICS`, without which no folder opens.
const BACKUP: u32 = 0x0200_0000;
/// `FILE_FLAG_OPEN_REPARSE_POINT`, which opens a link itself.
const UNFOLLOWED: u32 = 0x0020_0000;

/// Opens the folder at `path`, and refuses a link or anything else.
fn hold(path: &Path) -> io::Result<Folder> {
    let held = OpenOptions::new()
        .access_mode(ACCESS)
        .share_mode(SHARE)
        .custom_flags(BACKUP | UNFOLLOWED)
        .open(path)?;
    if ritornel_windows::file::is_link(&held)? || !held.metadata()?.is_dir() {
        return Err(not_plain());
    }
    Ok(Folder {
        held,
        path: path.to_owned(),
    })
}

fn entry(metadata: &Metadata) -> Entry {
    let kind = if metadata.file_type().is_symlink() {
        Kind::Other
    } else if metadata.is_dir() {
        Kind::Folder
    } else if metadata.is_file() {
        Kind::File
    } else {
        Kind::Other
    };
    Entry {
        kind,
        bytes: metadata.len(),
        modified_ms: metadata
            .modified()
            .ok()
            .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|since| i64::try_from(since.as_millis()).ok()),
    }
}

impl Folder {
    /// Opens the folder at `root`, following it if it is a link, as it was
    /// given.
    pub(crate) fn root(root: &Path) -> io::Result<Self> {
        hold(&fs::canonicalize(root)?)
    }

    /// The same folder, open once more.
    pub(crate) fn again(&self) -> io::Result<Self> {
        Ok(Self {
            held: self.held.try_clone()?,
            path: self.path.clone(),
        })
    }

    /// Whether this is still the folder at `path`. A volume taken away, or
    /// another mounted in its place, is not.
    pub(crate) fn is_at(&self, path: &Path) -> bool {
        let id = ritornel_windows::file::id_of(&self.held);
        id.is_ok_and(|mine| ritornel_windows::file::id(path).is_ok_and(|there| mine == there))
    }

    /// The path of `name` in it, as long as its own still leads to it.
    fn at(&self, name: &str) -> io::Result<PathBuf> {
        if self.is_at(&self.path) {
            Ok(self.path.join(name))
        } else {
            Err(io::Error::other("the folder is no longer at its path"))
        }
    }

    /// How much room the volume it is on has.
    pub(crate) fn storage(&self) -> io::Result<Storage> {
        let path = self.at("")?;
        let (free_bytes, total_bytes) = ritornel_windows::file::disk_space(&path)?;
        Ok(Storage {
            total_bytes,
            free_bytes,
            cluster_bytes: ritornel_windows::file::cluster_bytes(&path)?,
        })
    }

    pub(crate) fn folder(&self, name: &str) -> io::Result<Self> {
        hold(&self.at(name)?)
    }

    /// The folder `name`, made if it is not there.
    pub(crate) fn make(&self, name: &str) -> io::Result<Self> {
        match fs::create_dir(self.at(name)?) {
            Ok(()) => {}
            Err(there) if there.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        self.folder(name)
    }

    pub(crate) fn describe(&self, name: &str) -> io::Result<Entry> {
        Ok(entry(&fs::symlink_metadata(self.at(name)?)?))
    }

    /// Opens a plain file to read.
    pub(crate) fn read(&self, name: &str) -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(BACKUP | UNFOLLOWED)
            .open(self.at(name)?)?;
        if ritornel_windows::file::is_link(&file)? || !file.metadata()?.is_file() {
            return Err(not_plain());
        }
        Ok(file)
    }

    /// Makes a file that is not there yet.
    pub(crate) fn create(&self, name: &str) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(self.at(name)?)
    }

    /// Renames a file to a name nothing has, written through to the disk.
    pub(crate) fn rename_new(&self, name: &str, to: &Self, new: &str) -> io::Result<()> {
        ritornel_windows::file::rename_through(&self.at(name)?, &to.at(new)?)
    }

    /// Renames a file, in place of one that has that name, written through
    /// to the disk.
    pub(crate) fn rename_over(&self, name: &str, to: &Self, new: &str) -> io::Result<()> {
        ritornel_windows::file::replace_through(&self.at(name)?, &to.at(new)?)
    }

    pub(crate) fn remove(&self, name: &str) -> io::Result<()> {
        fs::remove_file(self.at(name)?)
    }

    /// Removes a folder, which must be empty.
    pub(crate) fn remove_folder(&self, name: &str) -> io::Result<()> {
        fs::remove_dir(self.at(name)?)
    }

    /// Whether nothing is in the folder, read no further than the first
    /// thing that is.
    pub(crate) fn is_empty(&self) -> io::Result<bool> {
        let first = fs::read_dir(self.at("")?)?.next().transpose()?;
        Ok(first.is_none())
    }

    /// Everything in the folder. What goes while it is read is left out.
    pub(crate) fn list(&self, stopped: &dyn Fn() -> bool) -> io::Result<Vec<(OsString, Entry)>> {
        let mut found = Vec::new();
        for item in fs::read_dir(self.at("")?)? {
            if stopped() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let item = item?;
            match fs::symlink_metadata(item.path()) {
                Ok(metadata) => found.push((item.file_name(), entry(&metadata))),
                Err(gone) if gone.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(found)
    }

    /// A folder cannot be flushed everywhere: a rename is written through
    /// instead.
    pub(crate) fn sync(&self) -> io::Result<()> {
        Ok(())
    }
}

/// Makes `link` a link to `target`: a junction to a folder, which anyone may
/// make, and a symbolic link to a file. `mklink` takes a `/` for the start of
/// a switch, so each path is written again with `\` between its parts.
#[cfg(test)]
pub(crate) fn link(target: &Path, link: &Path) {
    if !target.is_dir() {
        std::os::windows::fs::symlink_file(target, link)
            .expect("a symbolic link needs developer mode or an administrator on Windows");
        return;
    }
    let backslashed = |path: &Path| path.components().collect::<PathBuf>();
    let done = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(backslashed(link))
        .arg(backslashed(target))
        .output()
        .unwrap();
    assert!(done.status.success(), "{done:?}");
}
