use std::path::Path;

use crate::Error;

/// Non-Unix platforms inherit per-user directory ACLs rather than POSIX modes.
pub(crate) fn ensure_owner_only(_path: &Path, _create: bool) -> Result<(), Error> {
    Ok(())
}

/// Opening a directory handle fails with `AccessDenied` on Windows; rely on the
/// preceding file `sync_all`.
pub(crate) fn sync_dir(_path: &Path) -> Result<(), Error> {
    Ok(())
}
