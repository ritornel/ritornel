//! The folder target: a directory on a server's own disk, or on a volume that
//! comes and goes. It is the first device family, and is held to what every
//! family reached as a mounted volume is.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ritornel_device::mounted::{Eject, Family, Files, MountedSession};
use ritornel_device::{
    Description, DeviceDriver, DeviceError, DeviceSession, Marker, MetadataMode, ObjectKeyKind,
    ObjectPath, PlaySource, Probe, RootMarker, Token, Volume, VolumeIdentity,
};

use crate::transcode::COVER_SIZES;

/// Folders as a device family.
pub struct FolderDriver {
    plays: Vec<&'static str>,
    eject: Option<Arc<dyn Eject>>,
}

impl fmt::Debug for FolderDriver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FolderDriver")
            .field("plays", &self.plays)
            .finish_non_exhaustive()
    }
}

impl FolderDriver {
    /// The family, for a folder that takes the codecs `plays`, on a host
    /// that ejects a volume with `eject`.
    pub fn new(plays: Vec<&'static str>, eject: Option<Arc<dyn Eject>>) -> Self {
        Self { plays, eject }
    }
}

struct Folder;

impl Family for Folder {
    fn probe(&self, _: &Files) -> ritornel_device::Result<Probe> {
        Ok(Probe::default())
    }
}

impl DeviceDriver for FolderDriver {
    fn description(&self) -> Description {
        Description {
            family: "folder",
            icon: "folder",
            key_kind: ObjectKeyKind::Path,
            metadata_mode: MetadataMode::Embedded,
            plays: self.plays.clone(),
            cover_px: COVER_SIZES.to_vec(),
            play_source: PlaySource::None,
            max_path_bytes: Some(250),
            write_bps: 25_000_000,
        }
    }

    /// Whether `volume`'s root is a folder target's: it has a marker.
    fn recognises(&self, volume: &Volume) -> bool {
        marker_in(&volume.root).is_some()
    }

    fn open(&self, volume: &Volume) -> ritornel_device::Result<Box<dyn DeviceSession>> {
        Ok(Box::new(MountedSession::open(
            volume,
            Folder,
            self.eject.clone(),
        )?))
    }
}

/// The most of a marker that is read.
const MARKER_BYTES: usize = 64 * 1024;

/// The marker in a folder, where there is one that reads as such.
fn marker_in(folder: &Path) -> Option<RootMarker> {
    let files = Files::under(folder).ok()?;
    let text = files.text(Marker::Root.path(), MARKER_BYTES).ok()??;
    RootMarker::parse(&text).ok()
}

/// What a folder may not be, hold or lie inside.
#[derive(Debug, Clone, Copy)]
pub struct Overlaps<'a> {
    /// The library's own folders.
    pub library_roots: &'a [PathBuf],
    /// The server's data directory.
    pub data_dir: &'a Path,
    /// The other folder targets', and the players that are attached.
    pub targets: &'a [PathBuf],
}

/// Why a folder is no target.
#[derive(Debug)]
pub enum FolderRefused {
    /// It is not an absolute path to a folder that can be read.
    NotAFolder(io::Error),
    /// It is, holds or lies inside one of the library's own folders.
    Library,
    /// It is, holds or lies inside the data directory.
    DataDir,
    /// It is, holds or lies inside another target's folder.
    AnotherTarget,
    /// Its marker names a target that is bound elsewhere.
    Bound(Token),
}

impl fmt::Display for FolderRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAFolder(error) => write!(f, "the folder cannot be read: {error}"),
            Self::Library => f.write_str("the folder overlaps one of the library's own folders"),
            Self::DataDir => f.write_str("the folder overlaps the server's data directory"),
            Self::AnotherTarget => f.write_str("the folder overlaps another device's folder"),
            Self::Bound(_) => f.write_str("the folder is another device's, which is elsewhere"),
        }
    }
}

impl std::error::Error for FolderRefused {}

/// A folder, or the one above it that can be found, as the system names it.
/// What cannot be found is put back by name, so that one that is away now is
/// still told from what it holds.
fn resolved(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut at = path;
    loop {
        if let Ok(found) = std::fs::canonicalize(at) {
            return rest.iter().rev().fold(found, |to, part| to.join(part));
        }
        match (at.parent(), at.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                at = parent;
            }
            _ => return path.to_owned(),
        }
    }
}

/// Whether one of two folders is, holds or lies inside the other, by their
/// names and by what the system says they are: a folder mounted twice, or
/// reached by a name that differs by case, is one folder.
pub fn folders_overlap(a: &Path, b: &Path) -> bool {
    let (a, b) = (resolved(a), resolved(b));
    let inside = |inner: &Path, outer: &Path| {
        inner.starts_with(outer)
            || crate::folder_id(outer)
                .is_some_and(|id| inner.ancestors().any(|at| crate::folder_id(at) == Some(id)))
    };
    inside(&a, &b) || inside(&b, &a)
}

/// Checks that a folder may be a target, and gives its real path. `bound` is
/// where a target this library knows is bound, if it is.
pub fn check_folder(
    path: &Path,
    overlaps: &Overlaps<'_>,
    bound: impl FnOnce(Token) -> Option<PathBuf>,
) -> Result<PathBuf, FolderRefused> {
    if !path.is_absolute() {
        return Err(FolderRefused::NotAFolder(io::Error::new(
            io::ErrorKind::InvalidInput,
            "its path is not absolute",
        )));
    }
    let real = std::fs::canonicalize(path).map_err(FolderRefused::NotAFolder)?;
    Files::under(&real).map_err(|error| match error {
        DeviceError::Io(error) => FolderRefused::NotAFolder(error),
        other => FolderRefused::NotAFolder(io::Error::other(other.to_string())),
    })?;
    if folders_overlap(&real, overlaps.data_dir) {
        return Err(FolderRefused::DataDir);
    }
    if overlaps
        .library_roots
        .iter()
        .any(|root| folders_overlap(&real, root))
    {
        return Err(FolderRefused::Library);
    }
    if let Some(marker) = marker_in(&real)
        && bound(marker.target).is_some_and(|there| {
            // Where it was bound is another folder that is there still.
            marker_in(&there).is_some_and(|other| other.target == marker.target)
                && resolved(&there) != real
        })
    {
        return Err(FolderRefused::Bound(marker.target));
    }
    // Its own old place is not another's.
    if overlaps
        .targets
        .iter()
        .any(|target| resolved(target) != real && folders_overlap(&real, target))
    {
        return Err(FolderRefused::AnotherTarget);
    }
    Ok(real)
}

/// Whether a folder target is where this machine last had it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundRoot {
    /// It is, and its marker names its root.
    Here,
    /// It has no marker yet, and is not adopted.
    Unmarked,
    /// It is not there, or it is another's: `devices.addFolder` is given it
    /// again.
    Unbound,
}

/// Whether the folder at `path` is the target's, by its marker.
pub fn root_here(path: &Path, root: Token, adopted: bool) -> BoundRoot {
    match (marker_in(path), adopted) {
        (Some(marker), _) if marker.root == root => BoundRoot::Here,
        (None, false) if path.is_dir() => BoundRoot::Unmarked,
        _ => BoundRoot::Unbound,
    }
}

/// A removable folder the library knows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownFolder {
    /// Its target.
    pub target: Token,
    /// The root its marker names.
    pub root: Token,
    /// The volume it is on.
    pub volume: VolumeIdentity,
    /// Where it is on the volume. Empty for the volume's own root.
    pub relative_path: String,
}

/// Where a removable folder is now: on the volume it is known by, wherever
/// that is mounted, with a marker that names it. A path that worked before
/// is not asked: another card may be there.
pub fn find_folder(known: &KnownFolder, volumes: &[Volume]) -> Option<PathBuf> {
    let same = |volume: &&Volume| {
        known.volume.serial.is_some()
            && volume.identity.serial == known.volume.serial
            && volume.identity.bytes == known.volume.bytes
            && volume.identity.partition == known.volume.partition
    };
    // A path that is no path under a volume is on none.
    let relative = match known.relative_path.as_str() {
        "" => None,
        path => Some(ObjectPath::new(path)?),
    };
    volumes.iter().filter(same).find_map(|volume| {
        let marker = match &relative {
            None => Marker::Root.path().to_owned(),
            Some(relative) => format!("{relative}/{}", Marker::Root.path()),
        };
        // Read through the volume's own root, so that no link on the way to
        // the folder is followed.
        let files = Files::under(&volume.root).ok()?;
        let marker = RootMarker::parse(&files.text(&marker, MARKER_BYTES).ok()??).ok()?;
        if marker.target != known.target || marker.root != known.root {
            return None;
        }
        match &relative {
            None => Some(volume.root.clone()),
            Some(relative) => relative.under(&volume.root),
        }
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::testing::Scratch;

    const TARGET: Token = Token([1; 16]);
    const ROOT: Token = Token([2; 16]);

    fn mark(folder: &Path, target: Token, root: Token) {
        let path = folder.join(Marker::Root.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let marker = RootMarker {
            target,
            root,
            epoch: 1,
            run: None,
        };
        fs::write(path, marker.to_text()).unwrap();
    }

    fn dir(scratch: &Scratch, name: &str) -> PathBuf {
        let path = scratch.path().join(name);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn volume(root: &Path, serial: &str) -> Volume {
        Volume {
            root: root.to_owned(),
            identity: VolumeIdentity {
                serial: Some(serial.to_owned()),
                bytes: Some(1000),
                partition: None,
            },
            filesystem: None,
            removable: true,
            usb: None,
        }
    }

    #[test]
    fn a_folder_that_is_holds_or_lies_inside_anothers_is_refused() {
        let scratch = Scratch::new();
        let (library, data, other) = (
            dir(&scratch, "a/library"),
            dir(&scratch, "b/data"),
            dir(&scratch, "c/other"),
        );
        let inside = |of: &Path| {
            let path = of.join("inside");
            fs::create_dir_all(&path).unwrap();
            path
        };
        let away = scratch.path().join("d/away");
        let roots = [library.clone(), away.clone()];
        let targets = [other.clone()];
        let overlaps = Overlaps {
            library_roots: &roots,
            data_dir: &data,
            targets: &targets,
        };
        let check = |path: &Path| check_folder(path, &overlaps, |_| None);
        for path in [
            library.clone(),
            inside(&library),
            dir(&scratch, "a"),
            // Where a folder of the library's that is away would be.
            dir(&scratch, "d"),
        ] {
            assert!(
                matches!(check(&path), Err(FolderRefused::Library)),
                "{path:?}"
            );
        }
        for path in [data.clone(), inside(&data), dir(&scratch, "b")] {
            assert!(matches!(check(&path), Err(FolderRefused::DataDir)));
        }
        for path in [inside(&other), dir(&scratch, "c")] {
            assert!(matches!(check(&path), Err(FolderRefused::AnotherTarget)));
        }
        // Reached by another name, it is the same folder.
        let linked = scratch.path().join("linked");
        crate::platform::link_folder(&library, &linked);
        assert!(matches!(check(&linked), Err(FolderRefused::Library)));
        for path in [Path::new("relative"), &scratch.path().join("missing")] {
            assert!(matches!(check(path), Err(FolderRefused::NotAFolder(_))));
        }
        let file = scratch.path().join("file");
        fs::write(&file, b"").unwrap();
        assert!(matches!(check(&file), Err(FolderRefused::NotAFolder(_))));
        let good = dir(&scratch, "e/good");
        assert_eq!(check(&good).unwrap(), fs::canonicalize(&good).unwrap());
        // A name that begins the same is another folder.
        assert!(check(&dir(&scratch, "a/library-too")).is_ok());
    }

    #[test]
    fn a_marker_binds_a_folder_again_unless_its_target_is_bound_elsewhere() {
        let scratch = Scratch::new();
        let (old, new) = (dir(&scratch, "old"), dir(&scratch, "new"));
        let data = dir(&scratch, "data");
        mark(&new, TARGET, ROOT);
        let targets = [old.clone()];
        let overlaps = Overlaps {
            library_roots: &[],
            data_dir: &data,
            targets: &targets,
        };
        let check = || {
            check_folder(&new, &overlaps, |target| {
                (target == TARGET).then(|| old.clone())
            })
        };
        // Moved: where it was has no marker of it any more.
        assert!(check().is_ok());
        assert_eq!(root_here(&old, ROOT, true), BoundRoot::Unbound);
        assert_eq!(root_here(&new, ROOT, true), BoundRoot::Here);
        assert_eq!(root_here(&new, Token([9; 16]), true), BoundRoot::Unbound);
        assert_eq!(root_here(&old, ROOT, false), BoundRoot::Unmarked);
        let gone = scratch.path().join("gone");
        assert_eq!(root_here(&gone, ROOT, false), BoundRoot::Unbound);
        // Copied: both name it.
        mark(&old, TARGET, ROOT);
        assert!(matches!(check(), Err(FolderRefused::Bound(TARGET))));
        // Given again where it is, it is the same one.
        assert!(check_folder(&old, &overlaps, |_| Some(old.clone())).is_ok());
    }

    #[test]
    fn a_card_is_found_by_its_volume_and_its_marker_wherever_it_is_mounted() {
        let scratch = Scratch::new();
        let (first, second) = (dir(&scratch, "mnt/one"), dir(&scratch, "mnt/two"));
        let known = KnownFolder {
            target: TARGET,
            root: ROOT,
            volume: volume(&first, "card").identity,
            relative_path: "Sync/Music".to_owned(),
        };
        let folder = dir(&scratch, "mnt/two/Sync/Music");
        mark(&folder, TARGET, ROOT);
        assert_eq!(
            find_folder(&known, &[volume(&first, "other"), volume(&second, "card")]),
            Some(folder.clone())
        );
        // Through a link it is not found, nor by a path that leads elsewhere.
        let linked = dir(&scratch, "mnt/three");
        crate::platform::link_folder(&second.join("Sync"), &linked.join("Sync"));
        assert_eq!(find_folder(&known, &[volume(&linked, "card")]), None);
        for relative_path in ["../two/Sync/Music", "/Sync/Music", "Sync//Music"] {
            let odd = KnownFolder {
                relative_path: relative_path.to_owned(),
                ..known.clone()
            };
            assert_eq!(find_folder(&odd, &[volume(&second, "card")]), None);
        }
        // Another card there, another size, or one made anew.
        assert_eq!(find_folder(&known, &[volume(&second, "other")]), None);
        let mut resized = volume(&second, "card");
        resized.identity.bytes = Some(2000);
        assert_eq!(find_folder(&known, &[resized]), None);
        mark(&folder, TARGET, Token([9; 16]));
        assert_eq!(find_folder(&known, &[volume(&second, "card")]), None);
        // One whose volume has no serial is known by nothing.
        let nameless = KnownFolder {
            volume: VolumeIdentity::default(),
            ..known
        };
        let mut bare = volume(&second, "card");
        bare.identity = VolumeIdentity::default();
        mark(&folder, TARGET, ROOT);
        assert_eq!(find_folder(&nameless, &[bare]), None);
    }

    #[test]
    fn a_folder_is_a_device_like_any_other() {
        let scratch = Scratch::new();
        let driver = FolderDriver::new(vec!["mp3"], None);
        let root = dir(&scratch, "folder");
        assert!(!driver.recognises(&volume(&root, "card")));
        let mut session = driver.open(&volume(&root, "card")).unwrap();
        assert_eq!(session.probe().unwrap(), Probe::default());
        assert!(session.play_log().unwrap().play_logs().unwrap().is_empty());
        assert!(session.storage().unwrap().cluster_bytes > 0);
        mark(&root, TARGET, ROOT);
        assert!(driver.recognises(&volume(&root, "card")));
        assert!(
            driver
                .open(&volume(&scratch.path().join("away"), "card"))
                .is_err()
        );
        assert_eq!(driver.description().plays, ["mp3"]);
    }
}
