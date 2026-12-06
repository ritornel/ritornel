//! Links and directory permissions for filesystem tests.

#[cfg(unix)]
mod system {
    use std::path::Path;

    /// Makes `link` a symbolic link to the file `target`.
    pub fn link_file(target: &Path, link: &Path) {
        let done = std::os::unix::fs::symlink(target, link);
        assert!(done.is_ok(), "{done:?}");
    }

    /// Makes `link` a symbolic link to the folder `target`.
    pub fn link_folder(target: &Path, link: &Path) {
        let done = std::os::unix::fs::symlink(target, link);
        assert!(done.is_ok(), "{done:?}");
    }

    /// Lets the folder `dir` be listed, or not.
    pub fn set_listable(dir: &Path, listable: bool) {
        use std::os::unix::fs::PermissionsExt;
        let bits = if listable { 0o755 } else { 0o000 };
        let done = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(bits));
        assert!(done.is_ok(), "{done:?}");
    }
}

#[cfg(windows)]
mod system {
    use std::path::Path;

    /// Makes `link` a symbolic link to the file `target`. Windows lets only an
    /// administrator, or anyone on a machine in developer mode, make one.
    pub fn link_file(target: &Path, link: &Path) {
        let done = std::os::windows::fs::symlink_file(target, link);
        assert!(
            done.is_ok(),
            "a symbolic link needs developer mode or an administrator on Windows: {done:?}"
        );
    }

    /// Makes `link` a junction to the folder `target`, which anyone may make.
    /// `mklink` takes a `/` for the start of a switch, so each path is written
    /// again with `\` between its parts.
    pub fn link_folder(target: &Path, link: &Path) {
        let backslashed = |path: &Path| path.components().collect::<std::path::PathBuf>();
        let done = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(backslashed(link))
            .arg(backslashed(target))
            .output();
        assert!(
            done.as_ref().is_ok_and(|out| out.status.success()),
            "{done:?}"
        );
    }

    /// Lets the folder `dir` be listed, or not. Windows lets a process pass
    /// through a folder it may not list, so reading what is in it is denied
    /// too, by an entry each file inherits.
    pub fn set_listable(dir: &Path, listable: bool) {
        let mut icacls = std::process::Command::new("icacls");
        icacls.arg(dir);
        if listable {
            icacls.args(["/remove:d", "*S-1-1-0"]);
        } else {
            icacls.args(["/deny", "*S-1-1-0:(OI)(CI)(RD)"]);
        }
        let done = icacls.output();
        assert!(
            done.as_ref().is_ok_and(|out| out.status.success()),
            "{done:?}"
        );
    }
}

pub use system::{link_file, link_folder, set_listable};
