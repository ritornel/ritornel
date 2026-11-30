//! Any other Unix: no rename that refuses an occupied name.

use std::io;

pub(crate) use super::unix::*;

impl Folder {
    /// Renames a file to a name nothing has, which is looked at first.
    pub(crate) fn rename_new(&self, name: &str, to: &Self, new: &str) -> io::Result<()> {
        match to.describe(new) {
            Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
            Err(gone) if gone.kind() == io::ErrorKind::NotFound => self.rename_over(name, to, new),
            Err(error) => Err(error),
        }
    }
}

pub(crate) fn bypass_cache(_file: &std::fs::File) -> bool {
    false
}
