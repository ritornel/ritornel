//! macOS and Linux: a Unix with a rename that refuses an occupied name.

use std::io;

use rustix::fs::{RenameFlags, renameat_with};
use rustix::io::Errno;

pub(crate) use super::unix::*;

impl Folder {
    /// Renames a file to a name nothing has. Where the filesystem has no
    /// rename that refuses an occupied name, the name is looked at first.
    pub(crate) fn rename_new(&self, name: &str, to: &Self, new: &str) -> io::Result<()> {
        let missing = [Errno::INVAL, Errno::NOTSUP, Errno::OPNOTSUPP, Errno::NOSYS];
        match renameat_with(&self.0, name, &to.0, new, RenameFlags::NOREPLACE) {
            Err(error) if missing.contains(&error) => {}
            done => return Ok(done?),
        }
        match to.describe(new) {
            Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
            Err(gone) if gone.kind() == io::ErrorKind::NotFound => self.rename_over(name, to, new),
            Err(error) => Err(error),
        }
    }
}

/// Asks the OS to avoid retaining buffer-cache pages for `file` (`F_NOCACHE`
/// on macOS) so a follow-up signature read retries after a transient cache glitch.
/// Returns `true` when the request succeeded and a retry is worth attempting.
pub(crate) fn bypass_cache(file: &std::fs::File) -> bool {
    #[cfg(target_os = "macos")]
    {
        rustix::fs::fcntl_nocache(file, true).is_ok()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = file;
        false
    }
}
