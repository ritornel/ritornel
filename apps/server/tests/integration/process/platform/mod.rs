use std::path::Path;

#[cfg(unix)]
mod unix;

/// Checks owner-only mode bits on Unix, and existence on platforms without Unix modes.
pub(super) fn assert_private_mode(path: &Path) {
    assert!(path.exists(), "{}", path.display());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o077,
            0,
            "{}",
            path.display()
        );
    }
}
