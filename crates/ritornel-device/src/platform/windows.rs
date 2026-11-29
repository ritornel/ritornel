//! Windows: folders reached by path, each part looked at before it is used
//! and refused if it is a link or a junction.

use std::ffi::OsString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use super::{Entry, Kind, not_plain};
use crate::Storage;

/// A folder, by its path, which held no link below the root when it was
/// opened.
#[derive(Debug)]
pub(crate) struct Folder(PathBuf);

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
        let root = fs::canonicalize(root)?;
        if !root.is_dir() {
            return Err(not_plain());
        }
        Ok(Self(root))
    }

    pub(crate) fn folder(&self, name: &str) -> io::Result<Self> {
        match self.describe(name)?.kind {
            Kind::Folder => Ok(Self(self.0.join(name))),
            _ => Err(not_plain()),
        }
    }

    /// The folder `name`, made if it is not there.
    pub(crate) fn make(&self, name: &str) -> io::Result<Self> {
        match fs::create_dir(self.0.join(name)) {
            Ok(()) => {}
            Err(there) if there.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        self.folder(name)
    }

    pub(crate) fn describe(&self, name: &str) -> io::Result<Entry> {
        Ok(entry(&fs::symlink_metadata(self.0.join(name))?))
    }

    /// Opens a plain file to read.
    pub(crate) fn read(&self, name: &str) -> io::Result<File> {
        match self.describe(name)?.kind {
            Kind::File => File::open(self.0.join(name)),
            _ => Err(not_plain()),
        }
    }

    /// Makes a file that is not there yet.
    pub(crate) fn create(&self, name: &str) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(self.0.join(name))
    }

    /// Renames a file to a name nothing has.
    pub(crate) fn rename_new(&self, name: &str, to: &Self, new: &str) -> io::Result<()> {
        ritornel_windows::file::rename_through(&self.0.join(name), &to.0.join(new))
    }

    /// Renames a file, in place of one that has that name.
    pub(crate) fn rename_over(&self, name: &str, to: &Self, new: &str) -> io::Result<()> {
        fs::rename(self.0.join(name), to.0.join(new))
    }

    pub(crate) fn remove(&self, name: &str) -> io::Result<()> {
        fs::remove_file(self.0.join(name))
    }

    /// Removes a folder, which must be empty.
    pub(crate) fn remove_folder(&self, name: &str) -> io::Result<()> {
        fs::remove_dir(self.0.join(name))
    }

    /// Everything in the folder. What goes while it is read is left out.
    pub(crate) fn list(&self) -> io::Result<Vec<(OsString, Entry)>> {
        let mut found = Vec::new();
        for item in fs::read_dir(&self.0)? {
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

/// How much room the volume that holds `root` has.
pub(crate) fn storage(root: &Path) -> io::Result<Storage> {
    let (free_bytes, total_bytes) = ritornel_windows::file::disk_space(root)?;
    Ok(Storage {
        total_bytes,
        free_bytes,
        cluster_bytes: ritornel_windows::file::cluster_bytes(root)?,
    })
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
