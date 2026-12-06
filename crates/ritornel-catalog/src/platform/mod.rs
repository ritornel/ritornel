//! Filesystem operations used to walk and read a catalog root.

use std::fs::File;
use std::path::Path;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as system;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as system;

pub use ritornel_audio::platform::read_at;
pub(crate) use system::{Folder, entry_missing, file_id, met_a_link};
#[cfg(test)]
#[path = "../../../../fixtures/support/folders.rs"]
mod folders;
#[cfg(test)]
pub(crate) use folders::{link_file, link_folder, set_listable};

/// An error that says a folder holds something that may not be read.
pub(crate) fn refused(why: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, why.to_owned())
}

/// Opens `name` in the folders `dirs` under `root`, none of them nor the
/// file followed if it is a link, as [`Folder`] opens them.
pub(crate) fn open_inside(root: &Path, dirs: &[&str], name: &str) -> std::io::Result<File> {
    Folder::open_root(root)?
        .open_folder(dirs)?
        .open(name, false)
}

/// What a folder's listing says one of its entries is, without following
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Folder,
    /// A symbolic link, or on Windows a junction too.
    Link,
    /// A file, or anything else that is not a folder.
    Other,
}

/// What the system says of a file in a folder, following a link to it:
/// whether it is a regular file, its size, and when it was last modified,
/// in milliseconds since the epoch and 0 before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Described {
    pub(crate) is_file: bool,
    pub(crate) len: u64,
    pub(crate) mtime_ms: i64,
}
