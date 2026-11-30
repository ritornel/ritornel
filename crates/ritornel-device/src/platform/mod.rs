//! Everything that differs from one system to another, behind one set of
//! plain functions: a folder open on a mounted volume, reached one part of a
//! path at a time and through no link, and how much room the volume has.

use std::io;

#[cfg(unix)]
mod unix;

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
mod mac_linux;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
use mac_linux as system;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as system;

#[cfg(all(
    unix,
    not(any(target_os = "macos", target_os = "linux", target_os = "android"))
))]
mod other_unix;
#[cfg(all(
    unix,
    not(any(target_os = "macos", target_os = "linux", target_os = "android"))
))]
use other_unix as system;

#[cfg(test)]
pub(crate) use system::link;
pub(crate) use system::{Folder, bypass_cache};

/// What something in a folder is, without following it if it is a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    File,
    Folder,
    /// A link, or anything else that is neither.
    Other,
}

/// One thing in a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) kind: Kind,
    pub(crate) bytes: u64,
    pub(crate) modified_ms: Option<i64>,
}

/// The error for a link, or a file, where a folder or a file should be.
pub(crate) fn not_plain() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "a link, or not a plain file or folder, is in the way",
    )
}
