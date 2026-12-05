//! Links and directory permissions for filesystem tests.

#[cfg(unix)]
mod system {
    use std::path::Path;

    /// Makes `link` a symbolic link to the file `target`.
    pub(crate) fn link_file(target: &Path, link: &Path) {
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    /// Makes `link` a symbolic link to the folder `target`.
    pub(crate) fn link_folder(target: &Path, link: &Path) {
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    /// Lets the folder `dir` be listed, or not.
    pub(crate) fn set_listable(dir: &Path, listable: bool) {
        use std::os::unix::fs::PermissionsExt;
        let bits = if listable { 0o755 } else { 0o000 };
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(bits)).unwrap();
    }
}

#[cfg(windows)]
mod system {
    use std::path::Path;

    /// Makes `link` a symbolic link to the file `target`. Windows lets only an
    /// administrator, or anyone on a machine in developer mode, make one.
    pub(crate) fn link_file(target: &Path, link: &Path) {
        std::os::windows::fs::symlink_file(target, link)
            .expect("a symbolic link needs developer mode or an administrator on Windows");
    }

    /// Makes `link` a junction to the folder `target`, which anyone may make.
    /// `mklink` takes a `/` for the start of a switch, so each path is written
    /// again with `\` between its parts.
    pub(crate) fn link_folder(target: &Path, link: &Path) {
        let backslashed = |path: &Path| path.components().collect::<std::path::PathBuf>();
        let done = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(backslashed(link))
            .arg(backslashed(target))
            .output()
            .unwrap();
        assert!(done.status.success(), "{done:?}");
    }

    /// Lets the folder `dir` be listed, or not. Windows lets a process pass
    /// through a folder it may not list, so reading what is in it is denied
    /// too, by an entry each file inherits.
    pub(crate) fn set_listable(dir: &Path, listable: bool) {
        let mut icacls = std::process::Command::new("icacls");
        icacls.arg(dir);
        if listable {
            icacls.args(["/remove:d", "*S-1-1-0"]);
        } else {
            icacls.args(["/deny", "*S-1-1-0:(OI)(CI)(RD)"]);
        }
        let done = icacls.output().unwrap();
        assert!(done.status.success(), "{done:?}");
    }
}

pub(crate) use system::{link_file, link_folder, set_listable};
