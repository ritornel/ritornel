//! Unix clocks.

#[cfg(test)]
use std::fs::Metadata;
#[cfg(test)]
use std::path::Path;

use rustix::time::ClockId;

/// Milliseconds on the clock `clock`.
pub(super) fn clock_ms(clock: ClockId) -> i64 {
    let now = rustix::time::clock_gettime(clock);
    now.tv_sec
        .saturating_mul(1000)
        .saturating_add(now.tv_nsec / 1_000_000)
}

/// A file's mode, for a listing.
#[cfg(test)]
pub(crate) fn mode_of(metadata: &Metadata) -> String {
    use std::os::unix::fs::PermissionsExt;
    format!("{:o}", metadata.permissions().mode())
}

/// Makes nothing under `root` writable, or everything again.
#[cfg(test)]
pub(crate) fn seal(root: &Path, sealed: bool) {
    use std::os::unix::fs::PermissionsExt;
    let (folder, file) = if sealed {
        (0o555, 0o444)
    } else {
        (0o755, 0o644)
    };
    let mut folders = vec![root.to_owned()];
    while let Some(path) = folders.pop() {
        for entry in std::fs::read_dir(&path).unwrap() {
            let entry = entry.unwrap().path();
            if entry.is_dir() {
                folders.push(entry);
            } else {
                std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(file)).unwrap();
            }
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(folder)).unwrap();
    }
}
