//! Platform-specific positional file reads and link-safe root traversal.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as system;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as system;

pub use system::read_at;

#[cfg(all(feature = "confinement", feature = "test-helpers"))]
#[path = "../../../../fixtures/support/folders.rs"]
pub mod folders;

#[cfg(feature = "confinement")]
mod confined {
    use std::fs::File;
    use std::path::{Path, PathBuf};

    pub use super::system::{Folder, entry_missing, file_id, met_a_link, plain_name};

    /// What a folder's listing says one of its entries is, without following it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Kind {
        Folder,
        /// A symbolic link, or on Windows a junction too.
        Link,
        /// A file, or anything else that is not a folder.
        Other,
    }

    /// What the system says of a file in a folder, following a link to it:
    /// whether it is a regular file, its size, and when it was last modified,
    /// in milliseconds since the epoch and 0 before it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Described {
        pub is_file: bool,
        pub len: u64,
        pub mtime_ms: i64,
    }

    /// An error that says a folder holds something that may not be read.
    pub fn refused(why: &str) -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, why.to_owned())
    }

    /// Opens the file at `rel` under `root`, none of its folders nor the file
    /// followed if it is a link, as [`Folder`] opens them. A path whose parts
    /// fail [`plain_name`] is refused.
    pub fn open_inside(root: &Path, rel: &str) -> std::io::Result<File> {
        let (name, dirs) = plain_path(rel)?;
        Folder::open_root(root)?
            .open_folder(&dirs)?
            .open(name, false)
    }

    /// The file at `rel`, a path relative to `root` with `/` between its parts,
    /// as the system names it. Each part is joined in turn: a root in the `\\?\`
    /// form, as `canonicalize` gives on Windows, takes no `/` as a separator.
    pub fn under(root: &Path, rel: &str) -> PathBuf {
        let mut path = root.to_owned();
        path.extend(rel.split('/').filter(|part| !part.is_empty()));
        path
    }

    /// The name and the folders of `rel`, a path the walk found: refused if any
    /// component fails [`plain_name`] (empty, `.`, `..`, NUL, or on Windows `\` or
    /// `:`).
    pub fn plain_path(rel: &str) -> std::io::Result<(&str, Vec<&str>)> {
        let mut dirs: Vec<&str> = rel.split('/').collect();
        if dirs.iter().any(|part| !plain_name(part)) {
            return Err(refused("not a plain path"));
        }
        let name = dirs.pop().ok_or_else(|| refused("no path"))?;
        Ok((name, dirs))
    }

    /// Opens the file at `rel` under `root` without following symlinked or
    /// junctioned intermediate folders (`Folder::open_folder`); a link to the final
    /// file is followed. A path with an empty part, `.` or `..` is refused, and
    /// so is anything but a regular file.
    pub fn open_under(root: &Path, rel: &str) -> std::io::Result<File> {
        let (name, dirs) = plain_path(rel)?;
        let file = Folder::open_root(root)?
            .open_folder(&dirs)?
            .open(name, true)?;
        if !file.metadata()?.is_file() {
            return Err(refused("not a regular file"));
        }
        Ok(file)
    }

    /// Whether the file at `rel` under `root` is where [`open_under`] would look
    /// for it now: a plain path, none of whose folders below the root is a link or
    /// junction. Only missing intermediate paths are accepted (so the open that
    /// follows reports them missing); permission failures or links are refused.
    pub fn confined(root: &Path, rel: &str) -> bool {
        plain_path(rel).is_ok_and(|(_, dirs)| {
            match Folder::open_root(root).and_then(|r| r.open_folder(&dirs)) {
                Ok(_) => true,
                Err(error) => entry_missing(&error),
            }
        })
    }
}

#[cfg(feature = "confinement")]
pub use confined::*;

#[cfg(all(test, feature = "confinement", feature = "test-helpers"))]
mod tests {
    use super::*;

    #[test]
    fn confined_refuses_linked_intermediate_folders() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("root");
        let outside = scratch.path().join("outside");
        std::fs::create_dir_all(root.join("Artist")).unwrap();
        std::fs::create_dir_all(outside.join("Album")).unwrap();
        std::fs::write(outside.join("Album/01.flac"), b"flac").unwrap();
        folders::link_folder(&outside, &root.join("Artist/link"));

        assert!(!confined(&root, "Artist/link/Album/01.flac"));
        std::fs::create_dir_all(root.join("Artist/Real")).unwrap();
        std::fs::write(root.join("Artist/Real/01.flac"), b"flac").unwrap();
        assert!(confined(&root, "Artist/Real/01.flac"));
        assert!(!confined(&root, "../outside/Album/01.flac"));
        assert!(!confined(&root, ""));
        assert!(!confined(&root, "Artist/Real/01\0.flac"));
        #[cfg(windows)]
        {
            assert!(!confined(&root, "Artist/Real\\01.flac"));
            assert!(!confined(&root, "C:01.flac"));
        }
    }

    #[test]
    fn open_under_refuses_linked_intermediate_folders() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("root");
        let outside = scratch.path().join("outside");
        std::fs::create_dir_all(root.join("Artist")).unwrap();
        std::fs::create_dir_all(outside.join("Album")).unwrap();
        std::fs::write(outside.join("Album/01.flac"), b"flac").unwrap();
        folders::link_folder(&outside, &root.join("Artist/link"));

        assert!(open_under(&root, "Artist/link/Album/01.flac").is_err());
        std::fs::create_dir_all(root.join("Artist/Real")).unwrap();
        std::fs::write(root.join("Artist/Real/01.flac"), b"flac").unwrap();
        assert!(open_under(&root, "Artist/Real/01.flac").is_ok());
        assert!(open_under(&root, "Artist/Real/01\0.flac").is_err());
        #[cfg(windows)]
        {
            assert!(open_under(&root, "Artist/Real\\01.flac").is_err());
            assert!(open_under(&root, "C:01.flac").is_err());
        }
    }
}
