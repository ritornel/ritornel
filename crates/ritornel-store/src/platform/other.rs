use std::path::Path;

use crate::Error;

/// None to ask for: a new folder takes the ACL of the folder it is made in.
pub fn private_folder() -> Option<std::fs::Permissions> {
    None
}

/// Non-Unix platforms inherit per-user directory ACLs rather than POSIX modes.
pub(crate) fn ensure_owner_only(_path: &Path, _create: bool) -> Result<(), Error> {
    Ok(())
}

/// Opening a directory handle fails with `AccessDenied` on Windows; rely on the
/// preceding file `sync_all`.
pub(crate) fn sync_dir(_path: &Path) -> Result<(), Error> {
    Ok(())
}
