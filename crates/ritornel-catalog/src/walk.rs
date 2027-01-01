//! Walking a root: every audio file under it, with its size and when it
//! was last modified, and each folder's own images; and opening what it
//! found for the scan to read. The walk opens only folders, each relative
//! to the one before it and none followed if it is a link, and nothing is
//! ever written: a root is read-only to the server. See
//! "Scanning and audio hashing" and "Rescans and file moves" in
//! docs/internals/identity.md.

use std::io::{ErrorKind, Read};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};

use ritornel_domain::layout;

use crate::Error;
use crate::local_art;
use crate::media::MAX_PICTURE_BYTES;
use crate::platform::{Folder, Kind, entry_missing, met_a_link};

/// The extensions of the files a scan takes to be audio. A file Symphonia
/// cannot demux is here too, so that it is recorded as unreadable rather
/// than passed over.
const AUDIO_EXTENSIONS: [&str; 25] = [
    "flac", "mp3", "m4a", "m4b", "mp4", "aac", "ogg", "oga", "opus", "wav", "wave", "aif", "aiff",
    "aifc", "caf", "mka", "wma", "wv", "ape", "mpc", "dsf", "dff", "shn", "tta", "tak",
];

/// One file as the walk saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Seen {
    /// The path relative to the root, with `/` between its parts.
    pub(crate) path: String,
    pub(crate) size: u64,
    pub(crate) mtime_ms: i64,
}

/// A folder's identity: its device and inode on Unix, or its volume's serial
/// number and file index on Windows.
pub type FolderId = (u64, u64);

/// What a walk found.
#[derive(Debug, Default)]
pub(crate) struct Walked {
    /// Every audio file, in the order of their paths.
    pub(crate) files: Vec<Seen>,
    /// Images in preference order, keyed by the audio folder.
    pub(crate) images: local_art::Images,
    /// Image files and whether the last component was a link.
    image_files: Vec<(Seen, bool)>,
    /// Every file that may be a sidecar, by its name and size, in the order
    /// of their paths: a rip log, a CUE sheet, a checksum report, or a text
    /// file that may be a rip log. See "Disc layouts" in
    /// docs/internals/corrections.md.
    pub(crate) sidecars: Vec<Seen>,
    /// Files and folders passed over, with why: a name that is not UTF-8,
    /// a folder the server may not read, or one inside itself.
    pub(crate) skipped: Vec<(String, &'static str)>,
    /// The folders the walk did not go into, relative to the root, in the
    /// order of their paths: those the server may not read, and those inside
    /// themselves. What was known in them is not taken for gone.
    pub(crate) unreadable: Vec<String>,
    /// Which folder the root was when it was walked: its device and inode,
    /// or on Windows its volume's serial number and its file index. An
    /// unmounted disk leaves another folder at the same path.
    pub(crate) root_id: FolderId,
}

/// Which folder is at `path` now, if one is: its device and inode, or on
/// Windows its volume's serial number and its file index. A disk mounted
/// again is another folder at the same path.
pub fn folder_id(path: &Path) -> Option<FolderId> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_dir() {
        return None;
    }
    crate::platform::file_id(path, &metadata)
}

pub use ritornel_audio::platform::under;

test_helper! {
    /// The folder a file is in, relative to the root: empty at the root.
    fn folder_of(path: &str) -> &str {
        path.rsplit_once('/').map_or("", |(folder, _)| folder)
    }
}

/// The final path component of a root-relative `/`-separated path.
pub(crate) fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

pub use ritornel_audio::facts::mtime_ms;

/// Whether a scan skips this path component. Three leading dots can be
/// part of an album or track name.
pub fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.') && !name.starts_with("...")
}

fn is_audio(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, extension)| {
        AUDIO_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
    })
}

/// Names the folder `rel` as one the walk could not read, and drops what
/// it found in it before it was refused: all of it is left as it was.
fn unreadable(walked: &mut Walked, rel: &str) {
    let inside = |path: &str| {
        path.strip_prefix(rel)
            .is_some_and(|rest| rest.starts_with('/'))
    };
    walked.files.retain(|seen| !inside(&seen.path));
    walked.sidecars.retain(|seen| !inside(&seen.path));
    walked.image_files.retain(|(file, _)| !inside(&file.path));
    walked.unreadable.retain(|folder| !inside(folder));
    walked.unreadable.push(rel.to_owned());
    walked
        .skipped
        .push((rel.to_owned(), "the folder cannot be read"));
}

/// Lists the open folder `folder`, at `rel` under the root: its audio
/// files and images go into `walked`, and the folders in it are returned,
/// relative to the root, to be listed in their turn. What is in it is
/// described from the open folder, not by a path from the root.
fn list(
    folder: &Folder,
    rel: &str,
    walked: &mut Walked,
    stop: &AtomicBool,
) -> Result<Vec<String>, Error> {
    let mut folders = Vec::new();
    let entries = match folder.list() {
        Ok(entries) => entries,
        // A folder inside the root that the server may not read, as a
        // disk's `lost+found` is, is passed over and named, and what was
        // known in it is kept. Any other failure fails the walk, rather
        // than what the folder held being taken for gone.
        Err(error) if !rel.is_empty() && error.kind() == ErrorKind::PermissionDenied => {
            unreadable(walked, rel);
            return Ok(folders);
        }
        // Removed since it was opened: gone, as it would be had the walk
        // come a moment later.
        Err(error) if !rel.is_empty() && entry_missing(&error) => {
            return Ok(folders);
        }
        Err(error) => return Err(Error::Io(error)),
    };
    for (name, kind) in entries {
        if stop.load(Ordering::Relaxed) {
            return Ok(Vec::new());
        }
        let joined = |name: &str| {
            if rel.is_empty() {
                name.to_owned()
            } else {
                format!("{rel}/{name}")
            }
        };
        let Some(text) = name.to_str() else {
            walked
                .skipped
                .push((joined(&name.to_string_lossy()), "its name is not UTF-8"));
            continue;
        };
        // Hidden files, and the resource forks macOS leaves on other
        // file systems.
        if is_hidden_name(text) {
            continue;
        }
        let path = joined(text);
        if kind == Kind::Folder {
            folders.push(path);
            continue;
        }
        // Only a standard cover beside the audio can be a file link.
        let image = local_art::extension(text);
        if image && kind == Kind::Link && !local_art::standard_sibling(text) {
            continue;
        }
        // A link to an audio file or sidecar is followed. A link to a folder is not: it
        // could lead back to where the walk came from. A link that leads
        // nowhere, or round to itself, is passed over. A file removed
        // since the folder was listed is gone, as it would be had the walk
        // come a moment later. A file the server may not describe, a link
        // to one included, leaves the folder as one that cannot be read,
        // as does a folder that may be listed but not gone into, mode
        // `r--`, which says no only here. Any other failure fails the walk,
        // rather than a file being taken for gone.
        let described = match folder.describe(&name) {
            Ok(described) => described,
            Err(error) if kind == Kind::Link && (entry_missing(&error) || met_a_link(&error)) => {
                continue;
            }
            Err(error) if entry_missing(&error) => continue,
            Err(error) if !rel.is_empty() && error.kind() == ErrorKind::PermissionDenied => {
                unreadable(walked, rel);
                return Ok(Vec::new());
            }
            Err(error) => return Err(Error::Io(error)),
        };
        if !described.is_file {
            continue;
        }
        let seen = Seen {
            path,
            size: described.len,
            mtime_ms: described.mtime_ms,
        };
        if is_audio(text) {
            walked.files.push(seen);
        } else if image {
            // One too large to read is no folder image, so that a rescan
            // finds the images that were recorded.
            if seen.size > MAX_PICTURE_BYTES as u64 {
                continue;
            }
            walked.image_files.push((seen, kind == Kind::Link));
        } else if layout::kind(text).is_some() && seen.size <= layout::SIDECAR_MAX_BYTES {
            walked.sidecars.push(seen);
        }
    }
    Ok(folders)
}

/// What the walk asks of the system, which a test may answer instead.
struct Seams<'a> {
    /// Which folder is at the root's path once the walk is done.
    root_id: &'a (dyn Fn(&Path) -> Option<FolderId> + Sync),
    /// Which folder the one opened at `rel` under the root is: `""` for
    /// the root.
    id: &'a (dyn Fn(&str, &Folder) -> Option<FolderId> + Sync),
    /// Told of each folder under the root, by its path relative to the
    /// root, before it is opened.
    opening: &'a (dyn Fn(&str) + Sync),
}

fn opened_id(_: &str, folder: &Folder) -> Option<FolderId> {
    folder.id()
}

/// What the system says.
const SYSTEM: Seams<'static> = Seams {
    root_id: &folder_id,
    id: &opened_id,
    opening: &|_| {},
};

/// How many folders are listed at once. On a network share nearly all of a walk is
/// waiting, a round trip for each folder and file, and the share may be a small computer.
const WALKERS: usize = 8;

/// A folder to list, by its path relative to the root, with the identity of each folder
/// that it is inside.
type Listing = (String, Arc<[FolderId]>);

/// Lists the root and every folder under it, from a list of those still to go rather than
/// by recursion, so that how deep a tree goes costs no stack. The last found is taken
/// first, so that what is in a folder is opened soon after it was listed, with little time
/// to move meanwhile. A few are listed at once, each on a thread of its own, and end in no
/// set order: the walk sorts what they found. Once it hears that one failed, no other is
/// begun.
fn walk_tree(
    top: &Folder,
    walked: &mut Walked,
    stop: &AtomicBool,
    seams: &Seams<'_>,
) -> Result<(), Error> {
    // The root's identity is the one captured before the walk. It is not asked for again,
    // as a second answer might fail, and a loop back to the root would not be seen.
    let mut todo: Vec<Listing> = vec![(String::new(), Arc::from([walked.root_id]))];
    let mut listing = 0;
    // Room for all that can be on their way, so that none waits to be heard.
    let (done, ended) = mpsc::sync_channel(WALKERS);
    std::thread::scope(|scope| {
        loop {
            while listing < WALKERS
                && !stop.load(Ordering::Relaxed)
                && let Some(folder) = todo.pop()
            {
                let done = &done;
                scope.spawn(move || {
                    let mut found = Walked::default();
                    // A panic must not leave the walk waiting for this folder.
                    let list = || walk_folder(top, &folder, &mut found, stop, seams);
                    let listed = catch_unwind(AssertUnwindSafe(list));
                    let _ = done.send(listed.map(|below| below.map(|below| (found, below))));
                });
                listing += 1;
            }
            if listing == 0 {
                return Ok(());
            }
            let listed = (ended.recv()).map_err(|gone| Error::Io(std::io::Error::other(gone)))?;
            listing -= 1;
            let (found, below) = listed.unwrap_or_else(|panic| resume_unwind(panic))?;
            walked.files.extend(found.files);
            walked.image_files.extend(found.image_files);
            walked.sidecars.extend(found.sidecars);
            walked.skipped.extend(found.skipped);
            walked.unreadable.extend(found.unreadable);
            todo.extend(below);
        }
    })
}

/// Lists one folder, and returns the folders in it. One that is one of the folders it is
/// inside, as a bind mount can make, is passed over rather than gone round again. Every
/// folder under the open root `top` is opened from it, a part at a time and none followed if
/// it is a link: one on the way that has become a link since a folder was queued, or the
/// folder itself, leads nowhere, as a link to a folder found in a listing does.
fn walk_folder(
    top: &Folder,
    (rel, inside): &Listing,
    walked: &mut Walked,
    stop: &AtomicBool,
    seams: &Seams<'_>,
) -> Result<Vec<Listing>, Error> {
    let is_root = rel.is_empty();
    if !is_root {
        (seams.opening)(rel);
    }
    let folder = match top.open_folder(&parts(rel)) {
        Ok(folder) => folder,
        // A folder removed since its parent was listed is gone, with
        // all that was in it, as it would be had the walk come a moment
        // later.
        Err(error) if !is_root && (entry_missing(&error) || met_a_link(&error)) => {
            return Ok(Vec::new());
        }
        Err(error) if !is_root && error.kind() == ErrorKind::PermissionDenied => {
            unreadable(walked, rel);
            return Ok(Vec::new());
        }
        Err(error) => return Err(Error::Io(error)),
    };
    // Which folder was opened, asked of it rather than of a path. A
    // zero file index is what some network or virtual filesystems
    // return for every folder, so it proves no cycle. Both device and
    // index must match an ancestor (`FolderId` is `(device, index)`).
    let here = if is_root {
        None
    } else {
        (seams.id)(rel, &folder)
    }
    .filter(|&(_, index)| index != 0);
    // Not gone into, and what was known in it is kept, as in a folder
    // that cannot be read: its files may well still be there.
    if here.is_some_and(|here| inside.contains(&here)) {
        walked.unreadable.push(rel.clone());
        walked
            .skipped
            .push((rel.clone(), "the folder is inside itself"));
        return Ok(Vec::new());
    }
    let folders = list(&folder, rel, walked, stop)?;
    if folders.is_empty() {
        return Ok(Vec::new());
    }
    let inside: Arc<[FolderId]> = inside.iter().copied().chain(here).collect();
    let below = folders.into_iter().map(|rel| (rel, Arc::clone(&inside)));
    Ok(below.collect())
}

/// The parts of `rel`, a path the walk made relative to the root with `/`
/// between its parts: none for the root.
fn parts(rel: &str) -> Vec<&str> {
    rel.split('/').filter(|part| !part.is_empty()).collect()
}

pub use ritornel_audio::platform::{confined, open_under};

/// Reads the file at `rel` under `root` whole, as [`open_under`] opens it,
/// and of it at most `cap` bytes and one more, so that a file larger than
/// it may be is seen to be.
pub(crate) fn read_under(root: &Path, rel: &str, cap: u64) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    open_under(root, rel)?
        .take(cap.saturating_add(1))
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Walks a root. A root that is missing, is not a folder, has no identity
/// the system will give, or in which a whole walk finds no audio file at
/// all is offline, not empty: this is what a share that failed to mount
/// looks like, often with a `.DS_Store` at its mount point, and the scan
/// must not mark its files missing. Emptiness is decided by what the walk
/// counts, never by whether the folder has entries.
pub(crate) fn walk(root: &Path, stop: &AtomicBool) -> Result<Walked, Error> {
    walk_by(root, stop, &SYSTEM)
}

/// [`walk`], asking `seams` what it would ask the system.
fn walk_by(root: &Path, stop: &AtomicBool, seams: &Seams<'_>) -> Result<Walked, Error> {
    let offline = || Error::RootOffline {
        path: root.to_owned(),
    };
    // The root is opened once, and its identity asked of what was opened.
    // A root that cannot be told from another folder mounted at its path
    // later is not walked: nothing could prove that what the scan then
    // reads, or does not find, is of the folder it walked.
    let top = Folder::open_root(root).map_err(|_| offline())?;
    let mut walked = Walked {
        root_id: (seams.id)("", &top).ok_or_else(offline)?,
        ..Walked::default()
    };
    walk_tree(&top, &mut walked, stop, seams)?;
    // A walk that was asked to stop has not looked everywhere.
    if !stop.load(Ordering::Relaxed)
        && (walked.files.is_empty() || (seams.root_id)(root) != Some(walked.root_id))
    {
        return Err(offline());
    }
    walked.files.sort_by(|a, b| a.path.cmp(&b.path));
    walked.sidecars.sort_by(|a, b| a.path.cmp(&b.path));
    walked.unreadable.sort();
    walked.skipped.sort();
    walked.images = local_art::index(root, &walked.files, std::mem::take(&mut walked.image_files));
    Ok(walked)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Condvar, Mutex, Once};
    use std::time::Duration;

    use super::*;

    #[test]
    fn ellipsis_names_are_scanned_and_other_dot_names_are_hidden() {
        let scratch = tempfile::tempdir().unwrap();
        flacs(
            scratch.path(),
            &[
                "...Lanterns/...Intro.flac",
                ".hidden/track.flac",
                ".track.flac",
                "._fork.flac",
            ],
        );
        let walked = walk(scratch.path(), &AtomicBool::new(false)).unwrap();
        assert_eq!(
            walked.files.iter().map(|f| &f.path).collect::<Vec<_>>(),
            ["...Lanterns/...Intro.flac"]
        );
        assert!(walked.skipped.is_empty());
    }

    #[test]
    fn a_folders_jpeg_or_png_comes_before_its_images_of_other_formats() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        for name in [
            "01.flac",
            "cover.bmp",
            "cover.GIF",
            "cover.png",
            "folder.jpg",
            "front.webp",
        ] {
            std::fs::write(root.join(name), b"12345").unwrap();
        }
        let walked = walk(root, &AtomicBool::new(false)).unwrap();
        let images: Vec<&str> = walked.images[""]
            .iter()
            .map(|seen| seen.file.path.as_str())
            .collect();
        assert_eq!(
            images,
            [
                "cover.png",
                "folder.jpg",
                "cover.GIF",
                "cover.bmp",
                "front.webp"
            ]
        );
    }

    #[test]
    fn a_walk_finds_audio_and_folder_images_in_path_order_and_nothing_else() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        for path in [
            "b/02.flac",
            "b/01.MP3",
            "b/cover.jpg",
            "b/notes.txt",
            "b/rip.LOG",
            "b/misc/album.cue",
            "a/big.cue",
            "b/.hidden.flac",
            "a/deep/er/01.ogg",
            "a/Folder.PNG",
            "a/back.jpg",
            "top.wav",
        ] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"12345").unwrap();
        }
        let walked = walk(root, &AtomicBool::new(false)).unwrap();
        let paths: Vec<&str> = walked.files.iter().map(|seen| seen.path.as_str()).collect();
        assert_eq!(
            paths,
            ["a/deep/er/01.ogg", "b/01.MP3", "b/02.flac", "top.wav"]
        );
        assert!(
            walked
                .files
                .iter()
                .all(|seen| seen.size == 5 && seen.mtime_ms > 0)
        );
        let images: Vec<(&str, &str)> = walked
            .images
            .iter()
            .flat_map(|(folder, images)| {
                images
                    .iter()
                    .map(move |seen| (folder.as_str(), seen.file.path.as_str()))
            })
            .collect();
        assert_eq!(images, [("a", "a/Folder.PNG"), ("b", "b/cover.jpg")]);
        let sidecars: Vec<&str> = walked
            .sidecars
            .iter()
            .map(|seen| seen.path.as_str())
            .collect();
        assert_eq!(
            sidecars,
            ["a/big.cue", "b/misc/album.cue", "b/notes.txt", "b/rip.LOG"]
        );
        assert_eq!(folder_of("a/deep/er/01.ogg"), "a/deep/er");
        assert_eq!(folder_of("top.wav"), "");
    }

    #[test]
    fn a_folder_that_cannot_be_read_is_passed_over_and_named() {
        use crate::platform::set_listable;
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        for path in ["a/01.flac", "lost+found/02.flac", "b/c/03.flac"] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"12345").unwrap();
        }
        // As a disk's `lost+found` is.
        set_listable(&root.join("lost+found"), false);
        set_listable(&root.join("b/c"), false);
        let walked = walk(root, &AtomicBool::new(false));
        set_listable(&root.join("lost+found"), true);
        set_listable(&root.join("b/c"), true);
        let walked = walked.unwrap();
        let paths: Vec<&str> = walked.files.iter().map(|seen| seen.path.as_str()).collect();
        assert_eq!(paths, ["a/01.flac"]);
        assert_eq!(walked.unreadable, ["b/c", "lost+found"]);
        assert_eq!(
            walked.skipped,
            [
                ("b/c".to_owned(), "the folder cannot be read"),
                ("lost+found".to_owned(), "the folder cannot be read"),
            ]
        );
    }

    // A folder that may be listed but not gone into, mode `r--`: the mode
    // is the system's.
    #[cfg(unix)]
    #[test]
    fn a_folder_that_can_be_listed_but_not_gone_into_is_passed_over_too() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        for path in ["a/01.flac", "listed/02.flac", "listed/deeper/03.flac"] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"12345").unwrap();
        }
        let mode = |mode: u32| {
            std::fs::set_permissions(root.join("listed"), std::fs::Permissions::from_mode(mode))
                .unwrap();
        };
        mode(0o444);
        let walked = walk(root, &AtomicBool::new(false));
        mode(0o755);
        let walked = walked.unwrap();
        let paths: Vec<&str> = walked.files.iter().map(|seen| seen.path.as_str()).collect();
        assert_eq!(paths, ["a/01.flac"]);
        assert_eq!(walked.unreadable, ["listed"]);
    }

    #[test]
    fn a_deep_tree_is_walked_on_a_small_stack() {
        let scratch = tempfile::tempdir().unwrap();
        // Canonicalizing gives Windows the `\\?\` form for a path past
        // `MAX_PATH`.
        let root = std::fs::canonicalize(scratch.path()).unwrap();
        // Short names keep the deepest path inside every system's limit.
        let deep = (0..300).fold(root.clone(), |path, _| path.join("d"));
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("01.flac"), b"12345").unwrap();
        std::fs::write(root.join("top.flac"), b"12345").unwrap();
        let walk_root = root.clone();
        let walked = std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(move || walk(&walk_root, &AtomicBool::new(false)).unwrap())
            .unwrap()
            .join()
            .unwrap();
        let paths: Vec<&str> = walked.files.iter().map(|seen| seen.path.as_str()).collect();
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[0], format!("{}01.flac", "d/".repeat(300)));
        assert_eq!(paths[1], "top.flac");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_folder_that_is_one_it_is_inside_is_passed_over() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        let files = [
            "a/01.flac",
            "a/loop/02.flac",
            "b/c/03.flac",
            "b/c/up/04.flac",
            "b/loop/05.flac",
            "n/m/06.flac",
        ];
        for path in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"12345").unwrap();
        }
        // As bind mounts would make them: `a/loop` is the root again, and
        // `b/c/up` is `b`. `b/loop` is only another folder of the name, and
        // `n` and `n/m` have no identity, which proves nothing.
        let ids = [
            ("", Some((1, 1))),
            ("a", Some((1, 2))),
            ("a/loop", Some((1, 1))),
            ("b", Some((1, 3))),
            ("b/c", Some((1, 4))),
            ("b/c/up", Some((1, 3))),
            ("b/loop", Some((1, 5))),
            ("n", None),
            ("n/m", None),
        ];
        let id_of = |rel: &str| {
            ids.iter()
                .find(|(at, _)| *at == rel)
                .and_then(|(_, id)| *id)
        };
        let seams = Seams {
            root_id: &|_| id_of(""),
            id: &|rel, _| id_of(rel),
            ..SYSTEM
        };
        let walked = walk_by(root, &AtomicBool::new(false), &seams).unwrap();
        let paths: Vec<&str> = walked.files.iter().map(|seen| seen.path.as_str()).collect();
        assert_eq!(
            paths,
            ["a/01.flac", "b/c/03.flac", "b/loop/05.flac", "n/m/06.flac"]
        );
        let inside = "the folder is inside itself";
        assert_eq!(
            walked.skipped,
            [("a/loop".to_owned(), inside), ("b/c/up".to_owned(), inside)]
        );
        // What a scan knew in them is not taken for gone.
        assert_eq!(walked.unreadable, ["a/loop", "b/c/up"]);
    }

    #[test]
    fn loop_to_the_root_is_seen_by_the_identity_captured_first() {
        let scratch = tempfile::tempdir().unwrap();
        flacs(scratch.path(), &["01.flac", "a/loop/02.flac"]);
        let asked = AtomicBool::new(false);
        // The system gives the root's identity once. `a/loop` is the root again.
        let seams = Seams {
            root_id: &|_| Some((1, 1)),
            id: &|rel, _| match rel {
                "" if asked.swap(true, Ordering::Relaxed) => None,
                "" | "a/loop" => Some((1, 1)),
                _ => Some((1, 2)),
            },
            ..SYSTEM
        };
        let walked = walk_by(scratch.path(), &AtomicBool::new(false), &seams).unwrap();
        assert_eq!(walked.unreadable, ["a/loop"]);
        assert_eq!(walked.files.len(), 1);
    }

    #[test]
    fn a_zero_file_index_is_not_taken_for_a_cycle() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        for path in ["a/01.flac", "a/b/02.flac", "c/03.flac"] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"12345").unwrap();
        }
        // As an SMB redirector, FUSE or overlayfs returning a zero file
        // index for every folder: subfolders must still be walked, and
        // nothing is skipped as inside itself.
        for id in [(1, 0), (0, 0)] {
            let seams = Seams {
                root_id: &|_| Some(id),
                id: &|_, _| Some(id),
                ..SYSTEM
            };
            let walked = walk_by(root, &AtomicBool::new(false), &seams).unwrap();
            let paths: Vec<&str> = walked.files.iter().map(|seen| seen.path.as_str()).collect();
            assert_eq!(paths, ["a/01.flac", "a/b/02.flac", "c/03.flac"]);
            assert!(walked.skipped.is_empty(), "{:?}", walked.skipped);
            assert!(walked.unreadable.is_empty(), "{:?}", walked.unreadable);
        }
    }

    /// The walk's outcome, whatever the order it was found in, and without the times, as
    /// two trees are never made at once.
    fn outcome(mut walked: Walked) -> String {
        let images = std::mem::take(&mut walked.image_files);
        let mut images: Vec<_> = (images.into_iter())
            .map(|(seen, link)| (seen.path, seen.size, link))
            .collect();
        images.sort();
        let names = |seen: Vec<Seen>| {
            let mut names: Vec<_> = (seen.into_iter())
                .map(|seen| (seen.path, seen.size))
                .collect();
            names.sort();
            names
        };
        walked.skipped.sort();
        walked.unreadable.sort();
        format!(
            "{:?}\n{:?}\n{images:?}\n{:?}\n{:?}",
            names(walked.files),
            names(walked.sidecars),
            walked.skipped,
            walked.unreadable
        )
    }

    /// Makes the tree that `seed` stands for under `root`, and returns the folders in it
    /// that may not be read.
    fn random_tree(root: &Path, mut seed: u64) -> Vec<std::path::PathBuf> {
        use crate::platform::{link_file, link_folder, set_listable};
        let mut pick = |below: usize| {
            // A linear congruential generator, by its high bits.
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            usize::try_from(seed >> 33).unwrap() % below
        };
        let folders = [
            "a", "a b", "a-b", "a.b", "\u{e9}", "...x", ".hidden", "Artwork", "CD1", "gone",
            "late", "01.flac",
        ];
        let files = [
            "1.flac",
            "10.mp3",
            "2.ogg",
            ".3.flac",
            "cover.jpg",
            "back.png",
            "rip.log",
            "x.cue",
            "notes.md",
        ];
        flacs(root, &["top.flac"]);
        let (mut made, mut refused) = (vec![root.to_owned()], Vec::new());
        for turn in 0..60 {
            let within = made[pick(made.len())].clone();
            match pick(8) {
                0..=2 => {
                    let folder = within.join(folders[pick(folders.len())]);
                    if std::fs::create_dir(&folder).is_ok() {
                        made.push(folder);
                    }
                }
                3 => link_folder(&made[pick(made.len())], &within.join(format!("to{turn}"))),
                4 => {
                    let to = root.join(["top.flac", "nowhere.flac"][pick(2)]);
                    link_file(&to, &within.join(format!("link{turn}.flac")));
                }
                _ => std::fs::write(within.join(files[pick(files.len())]), b"12345").unwrap(),
            }
        }
        for folder in made.iter().skip(1) {
            // One that goes has nothing in it that would keep it.
            if pick(12) == 0 && !folder.iter().any(|part| part == "gone") {
                refused.push(folder.clone());
            }
        }
        // The deepest first, as nothing in a folder that is shut can be shut.
        for folder in refused.iter().rev() {
            set_listable(folder, false);
        }
        refused
    }

    #[test]
    fn random_trees_are_walked_as_in_turn() {
        // By their names, folders that are one they are inside, some with no identity, one
        // that goes and one that is filled just before they are opened.
        let id = |rel: &str, _: &Folder| match file_name(rel) {
            "a.b" => None,
            "a-b" => Some((1, 0)),
            name => Some((1, name.bytes().map(u64::from).sum::<u64>() % 9)),
        };
        for seed in 0..40 {
            type Walk<'a> = &'a dyn Fn(&Folder, &mut Walked, &Seams<'_>) -> Result<(), Error>;
            let walks: [Walk<'_>; 2] = [
                &|top, walked, seams| walk_tree(top, walked, &AtomicBool::new(false), seams),
                &|top, walked, seams| {
                    let mut todo: Vec<Listing> = vec![(String::new(), Arc::from([(1, 1)]))];
                    while let Some(next) = todo.pop() {
                        let stop = AtomicBool::new(false);
                        todo.extend(walk_folder(top, &next, walked, &stop, seams)?);
                    }
                    Ok(())
                },
            ];
            let [found, in_turn] = walks.map(|walk| {
                let scratch = tempfile::tempdir().unwrap();
                let root = scratch.path();
                let refused = random_tree(root, seed);
                let opening = |rel: &str| {
                    let path = under(root, rel);
                    match file_name(rel) {
                        "gone" => drop(std::fs::remove_dir_all(path)),
                        "late" => drop(std::fs::write(path.join("late.flac"), b"12345")),
                        _ => {}
                    }
                };
                let seams = Seams {
                    id: &id,
                    opening: &opening,
                    ..SYSTEM
                };
                let mut walked = Walked {
                    root_id: (1, 1),
                    ..Walked::default()
                };
                let ended = walk(&Folder::open_root(root).unwrap(), &mut walked, &seams);
                for folder in refused.iter().filter(|folder| folder.exists()) {
                    crate::platform::set_listable(folder, true);
                }
                // A link at the root into a folder that may not be read fails the walk, and a
                // folder that goes never does.
                let is_gone = |error: &Error| matches!(error, Error::Io(io) if entry_missing(io));
                assert!(!ended.as_ref().is_err_and(is_gone), "{ended:?}");
                ended.map_or_else(|error| format!("{error:?}"), |()| outcome(walked))
            });
            assert_eq!(found, in_turn, "the tree of {seed}");
        }
    }

    /// Walks `files` beside a folder that hangs until the walk comes to `until`, before
    /// which `change` happens. Returns the files found.
    fn found_beside_one_that_hangs(
        files: &[&str],
        until: &str,
        change: &(dyn Fn(&Path) + Sync),
    ) -> Vec<String> {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        flacs(root, files);
        std::fs::create_dir_all(under(root, until)).unwrap();
        std::fs::create_dir(root.join("hangs")).unwrap();
        let (opened, more) = (Mutex::new(false), Condvar::new());
        let opening = |rel: &str| {
            if rel == until {
                change(root);
                *opened.lock().unwrap() = true;
                more.notify_all();
            } else if rel == "hangs" {
                let limit = Duration::from_secs(60);
                let opened = opened.lock().unwrap();
                let waited = more.wait_timeout_while(opened, limit, |opened| !*opened);
                assert!(!waited.unwrap().1.timed_out(), "{until} was never opened");
            }
        };
        let seams = Seams {
            opening: &opening,
            ..SYSTEM
        };
        let walked = walk_by(root, &AtomicBool::new(false), &seams).unwrap();
        walked.files.into_iter().map(|seen| seen.path).collect()
    }

    #[test]
    fn album_renamed_while_another_folder_hangs_is_found() {
        let files = ["Artist/Old/01.flac"];
        // `scans` is opened once `Old` was listed.
        let found = found_beside_one_that_hangs(&files, "Artist/Old/scans", &|root| {
            std::fs::rename(root.join("Artist/Old"), root.join("Artist/New")).unwrap();
        });
        assert_eq!(found, files);
    }

    #[test]
    fn track_moved_down_while_another_folder_hangs_is_found_once() {
        let files = ["A/01.flac"];
        let found = found_beside_one_that_hangs(&files, "A/CD1/scans", &|root| {
            std::fs::rename(root.join("A/01.flac"), root.join("A/CD1/01.flac")).unwrap();
        });
        assert_eq!(found, files);
    }

    #[test]
    fn folders_found_last_are_opened_first() {
        let scratch = tempfile::tempdir().unwrap();
        for artist in 0..100 {
            std::fs::create_dir_all(scratch.path().join(format!("{artist}/Album"))).unwrap();
        }
        flacs(scratch.path(), &["01.flac"]);
        let (artists, before_an_album) = (AtomicUsize::new(0), Mutex::new(None));
        let opening = |rel: &str| {
            if rel.contains('/') {
                let artists = artists.load(Ordering::Relaxed);
                before_an_album.lock().unwrap().get_or_insert(artists);
            } else {
                artists.fetch_add(1, Ordering::Relaxed);
            }
        };
        let seams = Seams {
            opening: &opening,
            ..SYSTEM
        };
        walk_by(scratch.path(), &AtomicBool::new(false), &seams).unwrap();
        // No other artist is begun until an album that was found is done.
        let before = before_an_album.into_inner().unwrap().unwrap();
        assert!((1..=WALKERS).contains(&before), "{before} artists were");
    }

    // A name that is too long for a link to lead to is not "not found" on Unix.
    #[cfg(unix)]
    #[test]
    fn failure_in_one_folder_of_many_fails_the_walk() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        let files: Vec<String> = (0..50).map(|n| format!("{n}/CD1/01.flac")).collect();
        flacs(root, &files.iter().map(String::as_str).collect::<Vec<_>>());
        let link = root.join("25/CD1/02.flac");
        crate::platform::link_file(Path::new(&"x".repeat(300)), &link);
        let failed = walk(root, &AtomicBool::new(false));
        assert!(matches!(failed, Err(Error::Io(_))), "{failed:?}");
    }

    /// Walks a hundred folders of a file with `opening`. Returns how many were opened, and
    /// how the walk ended.
    fn hundred(
        stop: &AtomicBool,
        opening: &(dyn Fn() + Sync),
    ) -> (usize, std::thread::Result<Result<Walked, Error>>) {
        let scratch = tempfile::tempdir().unwrap();
        let files: Vec<String> = (0..100).map(|n| format!("{n}/01.flac")).collect();
        flacs(
            scratch.path(),
            &files.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        let opened = AtomicUsize::new(0);
        let seams = Seams {
            opening: &|_| {
                opened.fetch_add(1, Ordering::Relaxed);
                opening();
            },
            ..SYSTEM
        };
        let ended = catch_unwind(AssertUnwindSafe(|| walk_by(scratch.path(), stop, &seams)));
        (opened.into_inner(), ended)
    }

    #[test]
    fn stop_begins_no_other_folder() {
        let stop = AtomicBool::new(false);
        let (opened, ended) = hundred(&stop, &|| stop.store(true, Ordering::Relaxed));
        assert!((1..=WALKERS).contains(&opened), "{opened} were opened");
        assert!(ended.unwrap().is_ok());
    }

    #[test]
    fn panic_in_one_folder_is_the_walks_and_begins_no_other() {
        let (opened, ended) = hundred(&AtomicBool::new(false), &|| panic!("as asked"));
        assert_eq!(ended.unwrap_err().downcast_ref(), Some(&"as asked"));
        assert!((1..=WALKERS).contains(&opened), "{opened} were opened");
    }

    #[test]
    fn a_root_with_no_identity_is_offline() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        std::fs::write(root.join("01.flac"), b"12345").unwrap();
        // As a volume the system gives no identity for: what the scan
        // later finds there could be of any disk mounted at the path.
        let seams = Seams {
            root_id: &|_| None,
            id: &|_, _| None,
            ..SYSTEM
        };
        let refused = walk_by(root, &AtomicBool::new(false), &seams);
        assert!(
            matches!(&refused, Err(Error::RootOffline { path }) if path == root),
            "{refused:?}"
        );
        assert!(walk(root, &AtomicBool::new(false)).is_ok());
    }

    #[test]
    fn a_root_whose_identity_changes_during_the_walk_is_offline() {
        use std::sync::atomic::AtomicUsize;
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        std::fs::write(root.join("01.flac"), b"12345").unwrap();
        let calls = AtomicUsize::new(0);
        let seams = Seams {
            root_id: &|_| {
                let n = calls.fetch_add(1, Ordering::Relaxed);
                Some((1, 1 + n as u64))
            },
            ..SYSTEM
        };
        let refused = walk_by(root, &AtomicBool::new(false), &seams);
        assert!(
            matches!(&refused, Err(Error::RootOffline { path }) if path == root),
            "{refused:?}"
        );
    }

    /// Makes `files` under `root`, each a copy of the fixture FLAC.
    fn flacs(root: &Path, files: &[&str]) {
        let flac = std::fs::read(crate::fixtures().join("a.flac")).unwrap();
        for path in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, &flac).unwrap();
        }
    }

    /// Replaces the folder `rel` under `root` with a link to `outside`,
    /// moving the folder to `moved`.
    fn replace_with_link(root: &Path, rel: &str, outside: &Path, moved: &Path) {
        std::fs::rename(under(root, rel), moved).unwrap();
        crate::platform::link_folder(outside, &under(root, rel));
    }

    #[test]
    fn a_folder_above_a_queued_one_replaced_by_a_link_is_not_followed() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("root");
        let outside = scratch.path().join("outside");
        flacs(
            &root,
            &["top.flac", "Artist/Album/01.flac", "Artist/Other/02.flac"],
        );
        flacs(&outside, &["Album/escaped.flac", "Other/escaped.flac"]);
        let swapped = Once::new();
        // Once `Artist` is listed and both its folders are queued, and
        // before either is opened, `Artist` becomes a link to a folder
        // outside the root that holds folders of the same names.
        let opening = |rel: &str| {
            if rel.starts_with("Artist/") {
                swapped.call_once(|| {
                    replace_with_link(&root, "Artist", &outside, &scratch.path().join("moved"));
                });
            }
        };
        let seams = Seams {
            opening: &opening,
            ..SYSTEM
        };
        let walked = walk_by(&root, &AtomicBool::new(false), &seams).unwrap();
        assert!(swapped.is_completed());
        let paths: Vec<&str> = walked.files.iter().map(|seen| seen.path.as_str()).collect();
        assert_eq!(paths, ["top.flac"]);
        assert!(walked.skipped.is_empty(), "{:?}", walked.skipped);
    }

    #[test]
    fn a_folder_replaced_by_a_link_to_the_root_is_a_link_and_not_inside_itself() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("root");
        flacs(&root, &["a/01.flac", "b/02.flac"]);
        let swapped = Once::new();
        // Before the walk opens either sibling, one becomes a link to the
        // root: it is passed over as a link is, and what was known in it
        // is not kept as if it were a folder inside itself.
        let opening = |rel: &str| {
            swapped.call_once(|| {
                let other = if rel == "a" { "b" } else { "a" };
                let moved = scratch.path().join("moved");
                replace_with_link(&root, other, &root, &moved);
            });
        };
        let seams = Seams {
            opening: &opening,
            ..SYSTEM
        };
        let walked = walk_by(&root, &AtomicBool::new(false), &seams).unwrap();
        assert!(swapped.is_completed());
        assert_eq!(walked.files.len(), 1);
        assert!(walked.skipped.is_empty(), "{:?}", walked.skipped);
        assert!(walked.unreadable.is_empty(), "{:?}", walked.unreadable);
    }

    #[test]
    fn a_root_that_is_a_link_is_followed_and_what_was_opened_stays_open() {
        let scratch = tempfile::tempdir().unwrap();
        flacs(&scratch.path().join("real"), &["a/01.flac"]);
        flacs(&scratch.path().join("other"), &["a/elsewhere.flac"]);
        let root = scratch.path().join("root");
        crate::platform::link_folder(&scratch.path().join("real"), &root);
        let walked = walk(&root, &AtomicBool::new(false)).unwrap();
        let paths: Vec<&str> = walked.files.iter().map(|seen| seen.path.as_str()).collect();
        assert_eq!(paths, ["a/01.flac"]);
        // A root opened, and then pointed elsewhere: the folders opened in
        // it are still the ones it was.
        let top = Folder::open_root(&root).unwrap();
        std::fs::rename(&root, scratch.path().join("old-link")).unwrap();
        crate::platform::link_folder(&scratch.path().join("other"), &root);
        let names: Vec<_> = top.open_folder(&["a"]).unwrap().list().unwrap();
        assert_eq!(names, [("01.flac".into(), Kind::Other)]);
    }

    #[test]
    fn only_a_plain_path_to_a_regular_file_is_opened_for_the_scan() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        flacs(root, &["a/b.flac"]);
        assert!(open_under(root, "a/b.flac").is_ok());
        for rel in [
            "",
            "/a/b.flac",
            "a//b.flac",
            "a/b.flac/",
            "./a/b.flac",
            "a/../a/b.flac",
        ] {
            let refused = open_under(root, rel).unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::InvalidInput, "{rel}");
        }
        let folder = open_under(root, "a").unwrap_err();
        assert_eq!(folder.kind(), ErrorKind::InvalidInput, "{folder:?}");
    }

    // A pipe: the call that makes one is the system's.
    #[cfg(unix)]
    #[test]
    fn a_pipe_where_a_file_was_is_refused_without_waiting_for_a_writer() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        let done = std::process::Command::new("mkfifo")
            .arg(root.join("pipe.flac"))
            .output()
            .unwrap();
        assert!(done.status.success(), "{done:?}");
        let refused = open_under(root, "pipe.flac").unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::InvalidInput, "{refused:?}");
    }

    #[test]
    fn a_file_whose_folder_above_became_a_link_after_the_walk_is_not_read() {
        use crate::media::{FolderImageRead, UNAVAILABLE, read_file, read_folder_image};
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("root");
        let outside = scratch.path().join("outside");
        let files = ["Album/01.flac", "Album/cover.jpg", "Album/rip.log"];
        flacs(&root.join("Artist"), &files);
        flacs(&outside, &files);
        let walked = walk(&root, &AtomicBool::new(false)).unwrap();
        assert_eq!(walked.files.len(), 1);
        assert_eq!(walked.images.len(), 1);
        assert_eq!(walked.sidecars.len(), 1);
        let read = |rel: &str| read_file(&root, rel, 0, 0, Vec::new());
        assert!(read("Artist/Album/01.flac").audio.is_some());
        assert!(matches!(
            read_folder_image(&root, "Artist/Album/cover.jpg", 0),
            FolderImageRead::Read(_)
        ));
        assert!(read_under(&root, "Artist/Album/rip.log", 1 << 20).is_ok());

        // The scan reads what the walk found after it has walked: by then
        // `Artist` is a link to a folder outside the root.
        replace_with_link(&root, "Artist", &outside, &scratch.path().join("moved"));
        let payload = read("Artist/Album/01.flac");
        assert_eq!(payload.error.unwrap().kind, UNAVAILABLE);
        assert_eq!(payload.audio, None);
        assert_eq!(
            read_folder_image(&root, "Artist/Album/cover.jpg", 0),
            FolderImageRead::Absent
        );
        let refused = read_under(&root, "Artist/Album/rip.log", 1 << 20).unwrap_err();
        assert!(met_a_link(&refused), "{refused:?}");
        // A path that climbs out is refused before anything is opened.
        let climbs = read_under(&root, "../outside/Album/rip.log", 1 << 20).unwrap_err();
        assert_eq!(climbs.kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn a_path_is_confined_only_while_no_folder_below_the_root_is_a_link() {
        use crate::platform::{link_file, set_listable};
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("root");
        let outside = scratch.path().join("outside");
        flacs(&root.join("Artist"), &["Album/01.flac"]);
        flacs(&outside, &["Album/01.flac"]);
        link_file(
            &root.join("Artist/Album/01.flac"),
            &root.join("linked.flac"),
        );
        assert!(confined(&root, "Artist/Album/01.flac"));
        // A link to a file is followed, as the walk follows it, and a file
        // or folder that is not there is left for the open to say so.
        assert!(confined(&root, "linked.flac"));
        assert!(confined(&root, "Artist/Album/gone.flac"));
        assert!(confined(&root, "Artist/Gone/01.flac"));
        assert!(!confined(&root, "../outside/Album/01.flac"));
        assert!(!confined(&root, "Artist//Album/01.flac"));
        assert!(!confined(&root, ""));
        // A folder that cannot be opened to see what it is is not taken for
        // confined.
        set_listable(&root.join("Artist"), false);
        let denied = confined(&root, "Artist/Album/01.flac");
        set_listable(&root.join("Artist"), true);
        assert!(!denied);

        // A folder replaced by a link to one outside the root, after the
        // walk, is refused, as the scan refuses it.
        replace_with_link(&root, "Artist", &outside, &scratch.path().join("moved"));
        assert!(under(&root, "Artist/Album/01.flac").is_file());
        assert!(!confined(&root, "Artist/Album/01.flac"));
        assert!(open_under(&root, "Artist/Album/01.flac").is_err());
    }

    #[test]
    fn links_inside_the_root_are_passed_over_or_followed_as_they_were() {
        use crate::platform::{link_file, link_folder};
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        flacs(root, &["a/01.flac", "c/02.flac"]);
        // A link to a file is followed, a link to a folder is not, and a
        // link that leads nowhere is passed over: none stops the walk.
        link_file(&root.join("a/01.flac"), &root.join("a/linked.flac"));
        std::fs::create_dir(root.join("b")).unwrap();
        link_folder(&root.join("a"), &root.join("b/loop"));
        link_file(&root.join("gone.flac"), &root.join("c/dangling.flac"));
        let walked = walk(root, &AtomicBool::new(false)).unwrap();
        let paths: Vec<&str> = walked.files.iter().map(|seen| seen.path.as_str()).collect();
        assert_eq!(paths, ["a/01.flac", "a/linked.flac", "c/02.flac"]);
        assert!(walked.skipped.is_empty(), "{:?}", walked.skipped);
        assert!(walked.unreadable.is_empty(), "{:?}", walked.unreadable);
        // The scan reads a linked file as the walk found it.
        let payload = crate::media::read_file(root, "a/linked.flac", 0, 0, Vec::new());
        assert!(payload.audio.is_some(), "{:?}", payload.error);
    }

    #[test]
    fn a_file_in_a_folder_that_cannot_be_read_is_unavailable_to_the_scan() {
        use crate::platform::set_listable;
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        flacs(root, &["a/01.flac", "a/rip.log"]);
        set_listable(&root.join("a"), false);
        let payload = crate::media::read_file(root, "a/01.flac", 0, 0, Vec::new());
        let sidecar = read_under(root, "a/rip.log", 1 << 20);
        set_listable(&root.join("a"), true);
        assert_eq!(payload.error.unwrap().kind, crate::media::UNAVAILABLE);
        assert_eq!(payload.audio, None);
        let denied = sidecar.unwrap_err();
        assert_eq!(denied.kind(), ErrorKind::PermissionDenied, "{denied:?}");
    }

    #[test]
    fn the_walk_gives_each_file_the_size_and_time_the_system_does() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        flacs(root, &["a/01.flac", "02.flac"]);
        let walked = walk(root, &AtomicBool::new(false)).unwrap();
        assert_eq!(walked.files.len(), 2);
        // A rescan tells a changed file by these, so they must be what
        // `std` would have said.
        for seen in &walked.files {
            let metadata = std::fs::metadata(under(root, &seen.path)).unwrap();
            assert_eq!(seen.size, metadata.len());
            assert_eq!(seen.mtime_ms, mtime_ms(&metadata));
        }
    }

    // Only Linux keeps a name that is not UTF-8 as it was given.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_that_is_not_utf8_is_named_by_its_path_under_the_root() {
        use std::os::unix::ffi::OsStrExt;
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        std::fs::create_dir(root.join("a")).unwrap();
        std::fs::write(root.join("a/01.flac"), b"12345").unwrap();
        let name = std::ffi::OsStr::from_bytes(b"\xff.flac");
        std::fs::write(root.join(name), b"12345").unwrap();
        std::fs::write(root.join("a").join(name), b"12345").unwrap();
        let walked = walk(root, &AtomicBool::new(false)).unwrap();
        assert_eq!(
            walked.skipped,
            [
                ("a/\u{fffd}.flac".to_owned(), "its name is not UTF-8"),
                ("\u{fffd}.flac".to_owned(), "its name is not UTF-8"),
            ]
        );
    }

    #[test]
    fn a_root_that_is_missing_or_empty_is_offline() {
        let scratch = tempfile::tempdir().unwrap();
        let stop = AtomicBool::new(false);
        let hidden = scratch.path().join("mount-point");
        std::fs::create_dir(&hidden).unwrap();
        std::fs::write(hidden.join(".DS_Store"), b"Bud1").unwrap();
        let no_audio = scratch.path().join("no-audio");
        std::fs::create_dir_all(no_audio.join("a")).unwrap();
        std::fs::write(no_audio.join("a/cover.jpg"), b"jpeg").unwrap();
        for root in [
            scratch.path().join("never-mounted"),
            scratch.path().join("empty"),
            hidden,
            no_audio,
        ] {
            let _ = std::fs::create_dir(scratch.path().join("empty"));
            let refused = walk(&root, &stop);
            assert!(
                matches!(&refused, Err(Error::RootOffline { path }) if *path == root),
                "{refused:?}"
            );
        }
        // A file where the folder should be is no root either.
        let file = scratch.path().join("a-file");
        std::fs::write(&file, b"").unwrap();
        assert!(matches!(walk(&file, &stop), Err(Error::RootOffline { .. })));
    }
}
