use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::Error;

/// The permissions of a folder only the OS user can enter: `0700`.
pub fn private_folder() -> Option<std::fs::Permissions> {
    Some(std::fs::Permissions::from_mode(0o700))
}

/// Ensures a file-backed database (and any `-wal`/`-shm` sidecars) is
/// owner-only (`0600`) before and after opening.
pub(crate) fn ensure_owner_only(path: &Path, create: bool) -> Result<(), Error> {
    if create {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
        {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(Error::Io(err)),
        }
        return Ok(());
    }
    for suffix in ["", "-wal", "-shm"] {
        let mut os = path.as_os_str().to_owned();
        os.push(suffix);
        let file = PathBuf::from(os);
        match std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(Error::Io(err)),
        }
    }
    Ok(())
}

/// Flushes a directory entry update (such as a `hard_link`) to stable storage.
pub(crate) fn sync_dir(path: &Path) -> Result<(), Error> {
    std::fs::File::open(path)
        .and_then(|dir| dir.sync_all())
        .map_err(Error::Io)
}
