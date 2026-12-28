//! What every family reached as a mounted volume does the same way: reading
//! and writing plain files under a root, through no link, each write checked
//! against what this session saw and published whole or not at all.
//!
//! Every path is walked one part at a time from the root. A link on the way,
//! or a link where the file should be, is refused and never followed, so
//! nothing outside the root is read or written. Writes stay inside the music
//! root of the inventory they stand on and inside `.ritornel/`.

use std::collections::BTreeSet;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use unicode_normalization::UnicodeNormalization;

use crate::platform::{Folder, Kind, not_plain};
use crate::{
    Authority, Close, DeviceError, DeviceSession, Digest, Expected, InventoryPage, InventoryScope,
    Marker, MountedStorage, Object, ObjectKey, ObjectPath, PlayLog, PlayLogSource, Probe, Progress,
    Put, Result, RootMarker, SAMPLE_BYTES, Sidecars, Signature, Storage, Volume,
};

/// The folder Ritornel keeps on a device for itself.
const OWN: &str = ".ritornel";
/// Where a file is written before it has its name.
const STAGING: &str = "tmp";
/// How many objects a page of an inventory holds.
const PAGE: usize = 500;
/// The most a marker may hold.
const MARKER_BYTES: u64 = 64 * 1024;
/// How much is read and written at a time.
const BLOCK: usize = 64 * 1024;
/// What an AppleDouble file opens with.
pub const APPLE_DOUBLE: [u8; 4] = [0x00, 0x05, 0x16, 0x07];

/// Ejects a volume, and returns once it is safe to unplug. Each host's
/// system does it its own way, so the host hands one to a family.
pub trait Eject: Send + Sync {
    /// Ejects it.
    fn eject(&self, volume: &Volume) -> io::Result<()>;
}

/// What one family of mounted volumes knows besides.
pub trait Family: Send {
    /// What the device says it is.
    fn probe(&self, files: &Files) -> Result<Probe>;

    /// The logs it may keep of what it played: each log's name and its path
    /// under the storage root. One that is not there is passed over, and one
    /// that is no file is an error.
    fn logs(&self, _files: &Files) -> Result<Vec<(String, String)>> {
        Ok(Vec::new())
    }
}

/// The plain files under a root, to read. The root is held open, and what is
/// under it is reached through it alone: a volume taken away while it is
/// held, or another mounted at its path, is never taken for it.
#[derive(Debug)]
pub struct Files {
    held: Folder,
    root: PathBuf,
}

/// A path as its folders and its name, as long as each is one plain name on
/// every host.
fn parts<'a>(root: &Path, path: &'a ObjectPath) -> Result<(Vec<&'a str>, &'a str)> {
    let refused = || DeviceError::Io(not_plain());
    path.under(root).ok_or_else(refused)?;
    let mut folders: Vec<&str> = path.as_str().split('/').collect();
    let name = folders.pop().ok_or_else(refused)?;
    Ok((folders, name))
}

/// The path of a marker.
fn marker_path(marker: Marker) -> Result<ObjectPath> {
    named(marker.path())
}

/// A path the code names.
fn named(path: &str) -> Result<ObjectPath> {
    ObjectPath::new(path).ok_or_else(|| DeviceError::Io(not_plain()))
}

/// What a listing found at `path`, as an object names it. A name that no
/// object can have is listed as near as can be, as something in the way.
fn listed(path: String, bytes: u64, modified_ms: Option<i64>) -> Option<Object> {
    let key = ObjectPath::new(path.replace(['\\', '\0'], "\u{fffd}"))?;
    Some(Object {
        path: key.as_str().to_owned(),
        key: ObjectKey::Path(key),
        bytes,
        modified_ms,
    })
}

impl Files {
    /// The files under `root`, followed if it is a link, as it was given.
    pub fn under(root: &Path) -> Result<Self> {
        // Known by its real path, so that a link to it changed later does
        // not move it.
        let root = std::fs::canonicalize(root)?;
        Ok(Self {
            held: Folder::root(&root)?,
            root,
        })
    }

    /// Whether the root held is still what is at its path.
    fn is_there(&self) -> bool {
        self.held.is_at(&self.root)
    }

    fn folder(&self, folders: &[&str]) -> Result<Folder> {
        if !self.is_there() {
            return Err(DeviceError::Detached);
        }
        let mut at = self.held.again()?;
        for part in folders {
            at = at.folder(part)?;
        }
        Ok(at)
    }

    fn open(&self, path: &ObjectPath) -> Result<File> {
        let (folders, name) = parts(&self.root, path)?;
        Ok(self.folder(&folders)?.read(name)?)
    }

    /// Up to `len` bytes of the file at `path` from `offset`.
    pub fn read(&self, path: &ObjectPath, offset: u64, len: usize) -> Result<Vec<u8>> {
        let mut file = self.open(path)?;
        file.seek(SeekFrom::Start(offset))?;
        let mut bytes = Vec::new();
        file.take(len as u64).read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    /// A small text file, read as UTF-8 with what is not replaced. `None`
    /// where there is none.
    pub fn text(&self, path: &str, cap: usize) -> Result<Option<String>> {
        match self.read(&named(path)?, 0, cap) {
            Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
            Err(DeviceError::NotFound) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The UTF-8 names of all that is in a folder, in no order. Entries whose
    /// names are not valid UTF-8 are omitted. Empty where there is no such
    /// folder.
    pub fn names(&self, folder: &str) -> Result<Vec<String>> {
        let folders: Vec<&str> = folder.split('/').collect();
        let folder = match self.folder(&folders) {
            Ok(folder) => folder,
            Err(DeviceError::NotFound) => return Ok(Vec::new()),
            // A file or a link is where it, or one above it, would be.
            Err(DeviceError::Io(error)) if error.kind() == io::ErrorKind::InvalidInput => {
                return Ok(Vec::new());
            }
            Err(error) => return Err(error),
        };
        Ok(folder
            .list(&|| false)?
            .into_iter()
            .filter_map(|(name, _)| name.into_string().ok())
            .collect())
    }

    /// What is at `path`. `None` where nothing is, or a folder.
    fn object(&self, path: &ObjectPath) -> Result<Option<Object>> {
        let (folders, name) = parts(&self.root, path)?;
        let found = self
            .folder(&folders)
            .and_then(|folder| Ok(folder.describe(name)?));
        match found {
            Ok(entry) if entry.kind != Kind::Folder => Ok(Some(Object {
                key: ObjectKey::Path(path.clone()),
                path: path.as_str().to_owned(),
                bytes: if entry.kind == Kind::File {
                    entry.bytes
                } else {
                    0
                },
                modified_ms: entry.modified_ms,
            })),
            Ok(_) | Err(DeviceError::NotFound) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// What the file at `path` is told by.
    fn signature(&self, path: &ObjectPath) -> Result<Signature> {
        Ok(signature_of(&mut self.open(path)?)?)
    }

    /// What is in the way of these folders, where the first that is no folder
    /// is. `None` where none is in the way any more.
    fn obstruction(&self, folders: &[&str]) -> Result<Option<Object>> {
        let mut at = self.folder(&[])?;
        for (depth, name) in folders.iter().enumerate() {
            let entry = match at.describe(name) {
                Ok(entry) => entry,
                Err(gone) if gone.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            if entry.kind != Kind::Folder {
                let path = folders.get(..=depth).unwrap_or_default().join("/");
                let bytes = if entry.kind == Kind::File {
                    entry.bytes
                } else {
                    0
                };
                return Ok(listed(path, bytes, entry.modified_ms));
            }
            at = at.folder(name)?;
        }
        Ok(None)
    }

    /// Whether a file or a link is where a folder above `path` would be, so
    /// that nothing is there.
    fn is_obstructed(&self, path: &ObjectPath) -> Result<bool> {
        let (folders, _) = parts(&self.root, path)?;
        match self.folder(&folders) {
            Err(DeviceError::Io(error)) => Ok(error.kind() == io::ErrorKind::InvalidInput),
            _ => Ok(false),
        }
    }

    /// A failure to reach `path` as what it was: under what is no folder there
    /// is nothing.
    fn reached<T>(&self, path: &ObjectPath, done: Result<T>) -> Result<T> {
        match done {
            Err(DeviceError::Io(error)) if error.kind() == io::ErrorKind::InvalidInput => {
                Err(if self.is_obstructed(path)? {
                    DeviceError::NotFound
                } else {
                    DeviceError::Io(error)
                })
            }
            done => done,
        }
    }

    /// The folder `path` is in, held, and its name there.
    fn place<'a>(&self, path: &'a ObjectPath) -> Result<(Folder, &'a str)> {
        let (folders, name) = parts(&self.root, path)?;
        Ok((self.folder(&folders)?, name))
    }
}

/// All a file is told by, read whole from one open file.
pub fn whole_of(file: &mut File) -> io::Result<Expected> {
    let signature = signature_of(file)?;
    file.rewind()?;
    let mut hasher = blake3::Hasher::new();
    io::copy(file, &mut hasher)?;
    Ok(Expected {
        signature,
        digest: Digest(*hasher.finalize().as_bytes()),
    })
}

/// What two names are the same by, on any filesystem that ignores case or
/// composition. They compare by upper case, in which letters that are apart in
/// lower case are one, such as the two small sigmas, so a name goes through
/// both. Two names some filesystem tells apart may be the same here.
pub fn folded(path: &str) -> String {
    let composed: String = path.nfc().collect();
    composed.to_lowercase().to_uppercase().nfc().collect()
}

/// What a file is told by: its length, and the digest of its ends, or of all
/// of it where it is no longer than both.
pub fn signature_of(file: &mut File) -> io::Result<Signature> {
    let bytes = file.metadata()?.len();
    let mut hasher = blake3::Hasher::new();
    file.rewind()?;
    if bytes <= 2 * SAMPLE_BYTES {
        io::copy(file, &mut hasher)?;
    } else {
        io::copy(&mut Read::by_ref(file).take(SAMPLE_BYTES), &mut hasher)?;
        file.seek(SeekFrom::Start(bytes - SAMPLE_BYTES))?;
        io::copy(&mut Read::by_ref(file).take(SAMPLE_BYTES), &mut hasher)?;
    }
    Ok(Signature {
        bytes,
        sampled: Digest(*hasher.finalize().as_bytes()),
    })
}

/// `bytes` rounded up to whole clusters.
pub fn on_disk(bytes: u64, cluster: u64) -> u64 {
    bytes
        .div_ceil(cluster.max(1))
        .saturating_mul(cluster.max(1))
}

/// The inventory a session last began.
#[derive(Debug)]
struct Inventory {
    scope: InventoryScope,
    objects: Vec<Object>,
    /// The `._` files it saw, [`folded`].
    sidecars: BTreeSet<String>,
    /// The folders it saw inside the music root, [`folded`].
    folders: BTreeSet<String>,
    complete: bool,
}

/// A session on a mounted volume.
pub struct MountedSession<F> {
    volume: Volume,
    family: F,
    files: Files,
    inventory: Option<Inventory>,
    staged: u64,
    eject: Option<Arc<dyn Eject>>,
}

impl<F> fmt::Debug for MountedSession<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MountedSession")
            .field("volume", &self.volume)
            .finish_non_exhaustive()
    }
}

/// A failure to find a file that was written: a link, a folder, or nothing
/// is not that file.
fn not_what_was_written(error: DeviceError) -> DeviceError {
    match error {
        DeviceError::NotFound => DeviceError::Conflict(None),
        DeviceError::Io(error) if error.kind() == io::ErrorKind::InvalidInput => {
            DeviceError::Conflict(None)
        }
        other => other,
    }
}

/// What macOS names the file it keeps beside `name`, where the filesystem has
/// no extended attributes.
fn sidecar_of(name: &str) -> String {
    format!("._{name}")
}

/// Whether `name` in `folder` is a plain file that opens as an AppleDouble
/// does. `None` where nothing is there, or could be: `._` makes the longest
/// names too long.
fn is_apple_double(folder: &Folder, name: &str) -> Option<bool> {
    let mut header = [0; APPLE_DOUBLE.len()];
    match folder.read(name) {
        Ok(mut file) => Some(file.read_exact(&mut header).is_ok() && header == APPLE_DOUBLE),
        Err(error) => match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::InvalidFilename => None,
            _ => Some(false),
        },
    }
}

/// Removes `name` from `folder` if it is an AppleDouble and can be.
fn clear_double(folder: &Folder, name: &str) {
    if is_apple_double(folder, name) == Some(true) {
        let _ = folder.remove(name);
    }
}

/// Removes the folder `name` from `above` if nothing is in it. It is looked
/// into first, and beside: macOS removes one that holds only `._` files, and
/// with any folder what has its sidecar's name, whosever they are.
fn remove_empty(above: &Folder, name: &str) -> io::Result<()> {
    if !above.folder(name)?.is_empty()? || is_apple_double(above, &sidecar_of(name)) == Some(false)
    {
        return Err(io::ErrorKind::DirectoryNotEmpty.into());
    }
    above.remove_folder(name)
}

/// How many folders deep the music root is.
fn depth_of(music_root: Option<&ObjectPath>) -> usize {
    music_root.map_or(0, |root| root.as_str().split('/').count())
}

/// Checks `file` against `expected`, retrying once with [`crate::platform::bypass_cache`]
/// if the first sampled read disagrees (to guard against transient mass-storage
/// cache glitches on macOS).
fn check_signature(
    file: &mut File,
    expected: Signature,
) -> io::Result<std::result::Result<(), Signature>> {
    let found = signature_of(file)?;
    if found == expected {
        return Ok(Ok(()));
    }
    if crate::platform::bypass_cache(file) {
        let retry = signature_of(file)?;
        if retry == expected {
            return Ok(Ok(()));
        }
        return Ok(Err(retry));
    }
    Ok(Err(found))
}

/// Refuses unless `name` in `folder` is what `signature` says.
fn must_be_in(folder: &Folder, name: &str, signature: Signature) -> Result<()> {
    let mut file = folder
        .read(name)
        .map_err(|error| not_what_was_written(error.into()))?;
    match check_signature(&mut file, signature)
        .map_err(|error| not_what_was_written(error.into()))?
    {
        Ok(()) => Ok(()),
        Err(found) => Err(DeviceError::Conflict(Some(found))),
    }
}

impl<F: Family> MountedSession<F> {
    /// Opens a session on a volume. Without `eject` it cannot be ejected.
    pub fn open(volume: &Volume, family: F, eject: Option<Arc<dyn Eject>>) -> Result<Self> {
        Ok(Self {
            files: Files::under(&volume.root)?,
            volume: volume.clone(),
            family,
            inventory: None,
            staged: 0,
            eject,
        })
    }

    /// The inventory `authority` stands on, which this session completed.
    fn stands_on(&self, authority: &Authority) -> Result<&Inventory> {
        self.inventory
            .as_ref()
            .filter(|taken| taken.complete && taken.scope.inventory == authority.inventory)
            .ok_or(DeviceError::NotAuthorized)
    }

    /// Checks all an authority says: the inventory, and the root and epoch
    /// the marker on the device names.
    fn authorised(&mut self, authority: &Authority) -> Result<()> {
        self.stands_on(authority)?;
        let marker = self
            .read_marker(Marker::Root)?
            .and_then(|text| RootMarker::parse(&text).ok())
            .ok_or(DeviceError::NotAuthorized)?;
        if marker.root != authority.root || marker.epoch != authority.epoch {
            return Err(DeviceError::NotAuthorized);
        }
        Ok(())
    }

    /// Whether `path` is inside the music root an authority's inventory
    /// walked, and outside Ritornel's own folder.
    fn in_scope(&self, authority: &Authority, path: &ObjectPath) -> Result<()> {
        let music = &self.stands_on(authority)?.scope.music_root;
        let path = path.as_str();
        let inside = music.as_ref().is_none_or(|music| {
            path.strip_prefix(music.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
        });
        let own = path
            .split('/')
            .next()
            .is_some_and(|first| first.eq_ignore_ascii_case(OWN));
        if !inside || own {
            return Err(DeviceError::NotAuthorized);
        }
        Ok(())
    }

    /// A new staged file, with the folder it is in and its name there. What an
    /// earlier run left under a name, before anything may be cleared, is
    /// passed over.
    fn staged(&mut self) -> Result<(Folder, String, File)> {
        let staging = self.files.folder(&[])?.make(OWN)?.make(STAGING)?;
        loop {
            self.staged += 1;
            let name = format!("{}.part", self.staged);
            match staging.create(&name) {
                Ok(file) => return Ok((staging, name, file)),
                Err(there) if there.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn path_of<'a>(&self, key: &'a ObjectKey) -> Result<&'a ObjectPath> {
        match key {
            ObjectKey::Path(path) => Ok(path),
            ObjectKey::Persistent(_) => Err(DeviceError::Unsupported),
        }
    }

    /// Refuses unless the object at `path` is what `signature` says.
    fn must_be(&self, path: &ObjectPath, signature: Signature) -> Result<()> {
        match self.files.place(path) {
            Ok((folder, name)) => must_be_in(&folder, name, signature),
            Err(error) => Err(not_what_was_written(error)),
        }
    }

    /// Removes the folders above `path` that its going left empty, up to the
    /// music root.
    fn tidy(&self, path: &ObjectPath, music_root: Option<&ObjectPath>) {
        let kept = depth_of(music_root);
        let Ok((mut folders, _)) = parts(&self.files.root, path) else {
            return;
        };
        while folders.len() > kept {
            let Some(name) = folders.pop() else { return };
            let Ok(above) = self.files.folder(&folders) else {
                return;
            };
            // One that holds anything is kept. The sidecar macOS made beside
            // one it removes goes with it.
            if remove_empty(&above, name).is_err() {
                return;
            }
        }
    }

    /// Streams an object to a staged file, hashing it on the way, and
    /// checks that what arrived is what was declared.
    fn stage(
        mut file: File,
        expected: Expected,
        reader: &mut dyn Read,
        progress: &dyn Progress,
    ) -> Result<()> {
        let mut hasher = blake3::Hasher::new();
        let mut block = vec![0; BLOCK];
        let mut written: u64 = 0;
        loop {
            if progress.cancelled() {
                return Err(DeviceError::Cancelled);
            }
            let read = match reader.read(&mut block) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                // What is read is not the device: its failure is not the
                // device's, whatever its kind.
                Err(error) => return Err(DeviceError::Io(error)),
            };
            let bytes = block.get(..read).unwrap_or_default();
            written += read as u64;
            // No more is written than was declared and room was found for.
            if written > expected.signature.bytes {
                return Err(DeviceError::DigestMismatch);
            }
            file.write_all(bytes)?;
            hasher.update(bytes);
            progress.written(written);
        }
        if written != expected.signature.bytes
            || hasher.finalize() != blake3::Hash::from_bytes(expected.digest.0)
        {
            return Err(DeviceError::DigestMismatch);
        }
        file.sync_all()?;
        // Read again from the device before it has its name.
        if check_signature(&mut file, expected.signature)?.is_err() {
            return Err(DeviceError::DigestMismatch);
        }
        Ok(())
    }

    /// Publishes a staged file, or a replacement of one, and tidies what it
    /// replaced.
    fn publish(
        &self,
        staging: &Folder,
        staged: &str,
        put: &Put<'_>,
        music: Option<&ObjectPath>,
    ) -> Result<()> {
        let (folders, name) = parts(&self.files.root, put.path)?;
        let mut to = self.files.folder(&[])?;
        for part in &folders {
            to = to.make(part)?;
        }
        let replaced = match &put.replaces {
            Some(old) => Some((self.path_of(old.key)?, old)),
            None => None,
        };
        match replaced {
            // In place of the file that has the name, looked at again as
            // late as can be.
            Some((path, old)) if path == put.path && !old.delete_first => {
                must_be_in(&to, name, old.signature)?;
                staging.rename_over(staged, &to, name)?;
            }
            _ => match staging.rename_new(staged, &to, name) {
                Ok(()) => {}
                Err(there) if there.kind() == io::ErrorKind::AlreadyExists => {
                    return Err(DeviceError::Conflict(self.files.signature(put.path).ok()));
                }
                Err(error) => return Err(error.into()),
            },
        }
        to.sync()?;
        if let Some((path, old)) = replaced
            && path != put.path
            && !old.delete_first
        {
            // The new file stands. The old one goes only as it was, and a
            // failure says so: both are on the device then.
            self.remove_file(path, old.signature, music)?;
        }
        Ok(())
    }

    fn remove_file(
        &self,
        path: &ObjectPath,
        signature: Signature,
        music: Option<&ObjectPath>,
    ) -> Result<()> {
        let (folder, name) = self.files.place(path).map_err(not_what_was_written)?;
        // Looked at and removed in the one folder that is held.
        must_be_in(&folder, name, signature)?;
        folder.remove(name)?;
        folder.sync()?;
        drop(folder);
        self.tidy(path, music);
        Ok(())
    }

    /// The bytes a put needs free, and those it frees first.
    fn needs_room(&self, authority: &Authority, put: &Put<'_>) -> Result<()> {
        let room = self.files.folder(&[])?.storage()?;
        let freed = put
            .replaces
            .filter(|old| old.delete_first)
            .map_or(0, |old| on_disk(old.signature.bytes, room.cluster_bytes));
        let needed = on_disk(put.expected.signature.bytes, room.cluster_bytes)
            .saturating_add(authority.reserve_bytes);
        if room.free_bytes.saturating_add(freed) < needed {
            return Err(DeviceError::NoSpace);
        }
        Ok(())
    }

    /// The inventory of `scope`, whose pages are all still to be given.
    fn walk(&self, scope: &InventoryScope, stopped: &dyn Fn() -> bool) -> Result<Inventory> {
        let mut objects = Vec::new();
        let (mut sidecars, mut folders) = (BTreeSet::new(), BTreeSet::new());
        let start: Vec<String> = match &scope.music_root {
            Some(root) => root.as_str().split('/').map(str::to_owned).collect(),
            None => Vec::new(),
        };
        let mut todo = vec![start];
        while let Some(at) = todo.pop() {
            if stopped() {
                return Err(DeviceError::Cancelled);
            }
            let names: Vec<&str> = at.iter().map(String::as_str).collect();
            let folder = match self.files.folder(&names) {
                Ok(folder) => folder,
                // The music root is made by the first file in it.
                Err(DeviceError::NotFound) => continue,
                // A file or a link where a folder would be, the music root
                // itself or one above it included, is what is there.
                Err(DeviceError::Io(error)) if error.kind() == io::ErrorKind::InvalidInput => {
                    objects.extend(self.files.obstruction(&names)?);
                    continue;
                }
                Err(error) => return Err(error),
            };
            for (name, entry) in folder.list(stopped).map_err(|error| {
                if error.kind() == io::ErrorKind::Interrupted && stopped() {
                    DeviceError::Cancelled
                } else {
                    error.into()
                }
            })? {
                // Refuse non-UTF-8 entries explicitly instead of fabricating
                // lossy U+FFFD paths that can collide in unmanaged inventory.
                let Some(name) = name.to_str().map(str::to_owned) else {
                    let parent = if at.is_empty() {
                        ".".to_owned()
                    } else {
                        at.join("/")
                    };
                    return Err(DeviceError::Io(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("non-UTF-8 entry name {name:?} in {parent}"),
                    )));
                };
                if at.is_empty() && name.eq_ignore_ascii_case(OWN) {
                    continue;
                }
                let mut path = at.clone();
                path.push(name.clone());
                if entry.kind == Kind::Folder {
                    folders.insert(folded(&path.join("/")));
                    todo.push(path);
                    continue;
                }
                let path = path.join("/");
                if name.starts_with("._") {
                    sidecars.insert(folded(&path));
                }
                // A link is listed, as something in the way, and never
                // followed.
                let bytes = if entry.kind == Kind::File {
                    entry.bytes
                } else {
                    0
                };
                objects.extend(listed(path, bytes, entry.modified_ms));
            }
        }
        objects.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(Inventory {
            scope: scope.clone(),
            objects,
            sidecars,
            folders,
            complete: false,
        })
    }
}

impl<F: Family> DeviceSession for MountedSession<F> {
    fn probe(&mut self) -> Result<Probe> {
        let mut probe = self.family.probe(&self.files)?;
        if let Some(usb) = &self.volume.usb {
            let id = |id: Option<u16>| id.map(|id| format!("{id:04x}"));
            for (name, value) in [
                ("usb.vendor_id", id(usb.vendor_id)),
                ("usb.product_id", id(usb.product_id)),
                ("usb.vendor", usb.vendor.clone()),
                ("usb.product", usb.product.clone()),
                ("usb.speed", usb.speed.clone()),
            ] {
                if let Some(value) = value {
                    probe.raw.push((name.to_owned(), value));
                }
            }
        }
        Ok(probe)
    }

    fn inventory(
        &mut self,
        scope: &InventoryScope,
        cursor: Option<u64>,
        stopped: &dyn Fn() -> bool,
    ) -> Result<InventoryPage> {
        // A root that is no folder on this host is none on the device.
        if let Some(root) = &scope.music_root {
            parts(&self.files.root, root)?;
        }
        if cursor.is_none() {
            self.inventory = None;
            self.inventory = Some(self.walk(scope, stopped)?);
        }
        if stopped() {
            self.inventory = None;
            return Err(DeviceError::Cancelled);
        }
        let taken = self
            .inventory
            .as_mut()
            .filter(|taken| taken.scope == *scope)
            .ok_or(DeviceError::NotAuthorized)?;
        let from = cursor.map_or(Ok(0), usize::try_from).unwrap_or(usize::MAX);
        let objects: Vec<Object> = taken
            .objects
            .iter()
            .skip(from)
            .take(PAGE)
            .cloned()
            .collect();
        let to = from.saturating_add(objects.len());
        let next = (to < taken.objects.len()).then_some(to as u64);
        if next.is_none() {
            taken.complete = true;
        }
        Ok(InventoryPage { objects, next })
    }

    fn stat(&mut self, keys: &[ObjectKey]) -> Result<Vec<Option<Object>>> {
        // A volume taken away is not one that has lost its files.
        self.files.folder(&[])?;
        keys.iter()
            .map(|key| {
                let path = self.path_of(key)?;
                match self.files.reached(path, self.files.object(path)) {
                    Err(DeviceError::NotFound) => Ok(None),
                    done => done,
                }
            })
            .collect()
    }

    fn read_range(&mut self, key: &ObjectKey, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.files.read(self.path_of(key)?, offset, len)
    }

    fn signature(&mut self, key: &ObjectKey) -> Result<Signature> {
        let path = self.path_of(key)?;
        self.files.reached(path, self.files.signature(path))
    }

    fn whole(&mut self, key: &ObjectKey) -> Result<Expected> {
        let path = self.path_of(key)?;
        let mut file = self.files.reached(path, self.files.open(path))?;
        Ok(whole_of(&mut file)?)
    }

    fn storage(&mut self) -> Result<Storage> {
        Ok(self.files.folder(&[])?.storage()?)
    }

    fn read_marker(&mut self, marker: Marker) -> Result<Option<String>> {
        let path = marker_path(marker)?;
        let Some(found) = self.files.object(&path)? else {
            return Ok(None);
        };
        if found.bytes > MARKER_BYTES {
            return Ok(Some(String::new()));
        }
        let bytes = self.files.read(&path, 0, MARKER_BYTES as usize)?;
        Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
    }

    fn put(
        &mut self,
        authority: &Authority,
        put: Put<'_>,
        progress: &dyn Progress,
    ) -> Result<Object> {
        self.authorised(authority)?;
        self.in_scope(authority, put.path)?;
        let music = self.stands_on(authority)?.scope.music_root.clone();
        let mut occupied = self.files.object(put.path)?.is_some();
        if let Some(old) = &put.replaces {
            let path = self.path_of(old.key)?;
            self.in_scope(authority, path)?;
            self.must_be(path, old.signature)?;
            occupied &= path != put.path;
        }
        if occupied {
            return Err(DeviceError::Conflict(self.files.signature(put.path).ok()));
        }
        self.needs_room(authority, &put)?;
        let (staging, name, file) = self.staged()?;
        let first = match put.replaces.filter(|old| old.delete_first) {
            Some(old) => self.remove_file(self.path_of(old.key)?, old.signature, music.as_ref()),
            None => Ok(()),
        };
        let done = first
            .and_then(|()| Self::stage(file, put.expected, put.reader, progress))
            .and_then(|()| self.publish(&staging, &name, &put, music.as_ref()));
        if let Err(error) = done {
            // Gone already where it was published.
            let _ = staging.remove(&name);
            return Err(self.met(error));
        }
        match self.files.object(put.path)? {
            Some(object) if object.bytes == put.expected.signature.bytes => Ok(object),
            _ => Err(DeviceError::DigestMismatch),
        }
    }

    fn delete(
        &mut self,
        authority: &Authority,
        key: &ObjectKey,
        signature: Signature,
    ) -> Result<()> {
        self.authorised(authority)?;
        let path = self.path_of(key)?;
        self.in_scope(authority, path)?;
        let music = self.stands_on(authority)?.scope.music_root.clone();
        self.remove_file(path, signature, music.as_ref())
    }

    fn write_marker(&mut self, authority: &Authority, marker: Marker, text: &str) -> Result<()> {
        self.stands_on(authority)?;
        // It says what this authority is for and nothing else. What it
        // takes the place of may be another root's: the core adopted the
        // device knowing so.
        let says = RootMarker::parse(text).map_err(|_| DeviceError::NotAuthorized)?;
        if says.root != authority.root || says.epoch != authority.epoch {
            return Err(DeviceError::NotAuthorized);
        }
        let path = marker_path(marker)?;
        let (_, name) = parts(&self.files.root, &path)?;
        let (staging, staged, mut file) = self.staged()?;
        let written = file
            .write_all(text.as_bytes())
            .and_then(|()| file.sync_all())
            .and_then(|()| {
                drop(file);
                let own = self
                    .files
                    .folder(&[])
                    .map_err(io::Error::other)?
                    .folder(OWN)?;
                // Something that is not a plain file is not written over.
                match own.describe(name) {
                    Ok(there) if there.kind != Kind::File => return Err(not_plain()),
                    _ => {}
                }
                staging.rename_over(&staged, &own, name)?;
                own.sync()
            });
        if let Err(error) = written {
            let _ = staging.remove(&staged);
            return Err(self.met(error.into()));
        }
        Ok(())
    }

    fn remove_marker(&mut self, authority: &Authority, marker: Marker) -> Result<()> {
        self.stands_on(authority)?;
        let path = marker_path(marker)?;
        let (folders, name) = parts(&self.files.root, &path)?;
        // One that names something else is not this authority's to remove.
        if self.files.object(&path)?.is_some() {
            self.clear_partial(authority)?;
            let own = self.files.folder(&folders)?;
            if remove_empty(&own, STAGING).is_ok() {
                // macOS has taken it already.
                clear_double(&own, &sidecar_of(STAGING));
            }
            // Where another system forgets what macOS wrote, this would keep
            // the folder. It goes before the marker that allows it.
            clear_double(&own, &sidecar_of(name));
            own.remove(name)?;
        }
        let root = self.files.folder(&[])?;
        if let Ok(own) = root.folder(OWN) {
            let _ = remove_empty(&own, STAGING);
        }
        let _ = remove_empty(&root, OWN);
        root.sync()?;
        Ok(())
    }

    fn clear_partial(&mut self, authority: &Authority) -> Result<()> {
        self.authorised(authority)?;
        let staging = match self.files.folder(&[OWN, STAGING]) {
            Ok(folder) => folder,
            Err(DeviceError::NotFound) => return Ok(()),
            Err(error) => return Err(error),
        };
        for (name, entry) in staging.list(&|| false)? {
            if let Some(name) = name.to_str()
                && entry.kind == Kind::File
                && name.ends_with(".part")
            {
                match staging.remove(name) {
                    // macOS takes a file's sidecar with it.
                    Err(gone) if gone.kind() == io::ErrorKind::NotFound => {}
                    done => done?,
                }
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        self.files.folder(&[])?.sync()?;
        Ok(())
    }

    fn close(mut self: Box<Self>, how: Close) -> Result<()> {
        if how == Close::Keep {
            return Ok(());
        }
        self.flush()?;
        let Self {
            volume,
            files,
            eject,
            ..
        } = *self;
        // A volume whose root is held is in use, and is not ejected.
        drop(files);
        match eject {
            Some(eject) if volume.removable => Ok(eject.eject(&volume)?),
            _ => Err(DeviceError::Unsupported),
        }
    }

    fn mounted(&mut self) -> Option<&mut dyn MountedStorage> {
        Some(self)
    }

    fn play_log(&mut self) -> Option<&mut dyn PlayLogSource> {
        Some(self)
    }
}

impl<F: Family> MountedStorage for MountedSession<F> {
    fn clear_sidecars(&mut self, authority: &Authority, written: &[ObjectKey]) -> Result<Sidecars> {
        self.authorised(authority)?;
        let taken = self.stands_on(authority)?;
        let kept = depth_of(taken.scope.music_root.as_ref());
        let mut found = Sidecars {
            removed: 0,
            left: taken.sidecars.len() as u64,
        };
        let mut looked_at = BTreeSet::new();
        for key in written {
            let path = self.path_of(key)?;
            self.in_scope(authority, path)?;
            let (folders, name) = parts(&self.files.root, path)?;
            // Each folder above the file inside the music root that was made
            // since, and the file.
            let made = (kept..folders.len()).filter_map(|depth| {
                let path = folders.get(..=depth)?.join("/");
                let made = !taken.folders.contains(&folded(&path));
                made.then_some((folders.get(..depth)?, *folders.get(depth)?, Kind::Folder))
            });
            for (folders, name, kind) in made.chain([(folders.as_slice(), name, Kind::File)]) {
                let sidecar = sidecar_of(name);
                let mut beside = folders.to_vec();
                beside.push(&sidecar);
                let at = beside.join("/");
                if taken.sidecars.contains(&folded(&at)) || !looked_at.insert(at) {
                    continue;
                }
                let folder = match self.files.folder(folders) {
                    Ok(folder) => folder,
                    Err(DeviceError::NotFound) => continue,
                    Err(error) => return Err(error),
                };
                let Some(apple) = is_apple_double(&folder, &sidecar) else {
                    continue;
                };
                // Only beside what it is of.
                let is_there = folder.describe(name).is_ok_and(|there| there.kind == kind);
                if apple && is_there {
                    folder.remove(&sidecar)?;
                    found.removed += 1;
                } else {
                    found.left += 1;
                }
            }
        }
        Ok(found)
    }
}

impl<F: Family> PlayLogSource for MountedSession<F> {
    fn play_logs(&mut self) -> Result<Vec<PlayLog>> {
        let mut logs = Vec::new();
        for (name, path) in self.family.logs(&self.files)? {
            let path = named(&path)?;
            // What is there and is no file that can be read is an error, and
            // not no log.
            match self.files.reached(&path, self.files.open(&path)) {
                Ok(file) => logs.push(PlayLog {
                    name,
                    bytes: file.metadata()?.len(),
                }),
                Err(DeviceError::NotFound) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(logs)
    }

    fn read_play_log(&mut self, name: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        let (_, path) = self
            .family
            .logs(&self.files)?
            .into_iter()
            .find(|(log, _)| log == name)
            .ok_or(DeviceError::NotFound)?;
        self.files.read(&named(&path)?, offset, len)
    }
}

impl<F> MountedSession<F> {
    /// A failure as what it was: with the root gone, the device is.
    fn met(&self, error: DeviceError) -> DeviceError {
        let of_files = matches!(error, DeviceError::Io(_) | DeviceError::NotFound);
        if of_files && !self.files.is_there() {
            return DeviceError::Detached;
        }
        error
    }
}

#[cfg(test)]
mod tests;
